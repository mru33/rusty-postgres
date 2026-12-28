//! Simple predicates that can be evaluated on decoded or encoded values.

use std::cmp::Ordering;

use rusty_types::Datum;

use crate::column::ColumnKind;

/// A comparison key for a datum or an encoded column code.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Key {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Key {
    pub(crate) fn of_datum(value: &Datum) -> Option<Self> {
        match value {
            Datum::Bool(value) => Some(Self::Bool(*value)),
            Datum::Int2(value) => Some(Self::Int(i64::from(*value))),
            Datum::Int4(value) => Some(Self::Int(i64::from(*value))),
            Datum::Int8(value) => Some(Self::Int(*value)),
            Datum::Float4(value) => Some(Self::Float(f64::from(*value))),
            Datum::Float8(value) => Some(Self::Float(*value)),
            Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => {
                Some(Self::Text(value.clone()))
            }
            Datum::Bytea(value) => Some(Self::Bytes(value.clone())),
            _ => None,
        }
    }

    pub(crate) fn of_code(kind: ColumnKind, code: u64) -> Option<Self> {
        match kind {
            ColumnKind::Bool => Some(Self::Bool(code != 0)),
            ColumnKind::Int2 => Some(Self::Int(i64::from(code as i16))),
            ColumnKind::Int4 => Some(Self::Int(i64::from(code as i32))),
            ColumnKind::Int8 => Some(Self::Int(code as i64)),
            ColumnKind::Float4 => Some(Self::Float(f64::from(f32::from_bits(code as u32)))),
            ColumnKind::Float8 => Some(Self::Float(f64::from_bits(code))),
            ColumnKind::Null
            | ColumnKind::Text
            | ColumnKind::Json
            | ColumnKind::Jsonb
            | ColumnKind::Bytea
            | ColumnKind::TsVector => None,
        }
    }

    /// Compares two keys. `Ok(None)` means the comparison is unordered (NaN),
    /// `Err(())` means the keys have incompatible types.
    pub(crate) fn compare(&self, other: &Self) -> Result<Option<Ordering>, ()> {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => Ok(Some(a.cmp(b))),
            (Self::Int(a), Self::Int(b)) => Ok(Some(a.cmp(b))),
            (Self::Text(a), Self::Text(b)) => Ok(Some(a.cmp(b))),
            (Self::Bytes(a), Self::Bytes(b)) => Ok(Some(a.cmp(b))),
            (Self::Float(a), Self::Float(b)) => Ok(float_order(*a, *b)),
            (Self::Int(a), Self::Float(b)) => Ok(float_order(*a as f64, *b)),
            (Self::Float(a), Self::Int(b)) => Ok(float_order(*a, *b as f64)),
            _ => Err(()),
        }
    }
}

fn float_order(a: f64, b: f64) -> Option<Ordering> {
    if a.is_nan() || b.is_nan() {
        None
    } else {
        a.partial_cmp(&b)
    }
}

/// A simple SQL predicate.
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    /// `column = value`.
    Eq(Datum),
    /// `column < value`.
    Lt(Datum),
    /// `column <= value`.
    Le(Datum),
    /// `column > value`.
    Gt(Datum),
    /// `column >= value`.
    Ge(Datum),
    /// `column IS NULL`.
    IsNull,
    /// `column IS NOT NULL`.
    IsNotNull,
    /// `column BETWEEN low AND high` (inclusive).
    Between(Datum, Datum),
    /// `column LIKE 'prefix%'` (case-sensitive prefix).
    LikePrefix(String),
    /// `column IN (values...)`.
    In(Vec<Datum>),
}

impl Predicate {
    /// Evaluates the predicate on a decoded value.
    #[must_use]
    pub fn matches(&self, value: &Datum) -> bool {
        if value.is_null() {
            return matches!(self, Self::IsNull);
        }
        let Some(key) = Key::of_datum(value) else {
            return false;
        };
        self.matches_key(&key).unwrap_or(false)
    }

    /// Evaluates the predicate on a comparison key.
    ///
    /// `Err(())` means the predicate cannot be answered for this key.
    pub(crate) fn matches_key(&self, key: &Key) -> Result<bool, ()> {
        match self {
            Self::IsNull => Ok(false),
            Self::IsNotNull => Ok(true),
            Self::Eq(literal) => {
                let literal = Key::of_datum(literal).ok_or(())?;
                Ok(match key.compare(&literal)? {
                    Some(ordering) => ordering == Ordering::Equal,
                    None => false,
                })
            }
            Self::Lt(literal) => {
                let literal = Key::of_datum(literal).ok_or(())?;
                Ok(match key.compare(&literal)? {
                    Some(ordering) => ordering == Ordering::Less,
                    None => false,
                })
            }
            Self::Le(literal) => {
                let literal = Key::of_datum(literal).ok_or(())?;
                Ok(match key.compare(&literal)? {
                    Some(ordering) => ordering != Ordering::Greater,
                    None => false,
                })
            }
            Self::Gt(literal) => {
                let literal = Key::of_datum(literal).ok_or(())?;
                Ok(match key.compare(&literal)? {
                    Some(ordering) => ordering == Ordering::Greater,
                    None => false,
                })
            }
            Self::Ge(literal) => {
                let literal = Key::of_datum(literal).ok_or(())?;
                Ok(match key.compare(&literal)? {
                    Some(ordering) => ordering != Ordering::Less,
                    None => false,
                })
            }
            Self::Between(low, high) => {
                let low = Key::of_datum(low).ok_or(())?;
                let high = Key::of_datum(high).ok_or(())?;
                let lower = key.compare(&low)?;
                let upper = key.compare(&high)?;
                Ok(matches!(lower, Some(Ordering::Greater | Ordering::Equal))
                    && matches!(upper, Some(Ordering::Less | Ordering::Equal)))
            }
            Self::LikePrefix(prefix) => match key {
                Key::Text(text) => Ok(text.starts_with(prefix)),
                _ => Err(()),
            },
            Self::In(values) => {
                let mut unknown = false;
                for value in values {
                    let Some(literal) = Key::of_datum(value) else {
                        unknown = true;
                        continue;
                    };
                    match key.compare(&literal) {
                        Ok(Some(Ordering::Equal)) => return Ok(true),
                        Ok(_) => {}
                        Err(()) => unknown = true,
                    }
                }
                if unknown { Err(()) } else { Ok(false) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(value: i64) -> Datum {
        Datum::Int8(value)
    }

    #[test]
    fn comparisons_and_between() {
        assert!(Predicate::Eq(int(3)).matches(&int(3)));
        assert!(!Predicate::Eq(int(3)).matches(&int(4)));
        assert!(Predicate::Lt(int(3)).matches(&int(2)));
        assert!(Predicate::Le(int(3)).matches(&int(3)));
        assert!(Predicate::Gt(int(3)).matches(&int(4)));
        assert!(Predicate::Ge(int(3)).matches(&int(3)));
        assert!(Predicate::Between(int(2), int(4)).matches(&int(3)));
        assert!(!Predicate::Between(int(2), int(4)).matches(&int(5)));
    }

    #[test]
    fn null_semantics() {
        assert!(Predicate::IsNull.matches(&Datum::Null));
        assert!(!Predicate::IsNotNull.matches(&Datum::Null));
        assert!(!Predicate::Eq(int(1)).matches(&Datum::Null));
        assert!(!Predicate::Between(int(0), int(2)).matches(&Datum::Null));
    }

    #[test]
    fn floats_and_nan() {
        assert!(Predicate::Lt(Datum::Float8(2.0)).matches(&Datum::Float8(1.0)));
        assert!(!Predicate::Eq(Datum::Float8(f64::NAN)).matches(&Datum::Float8(f64::NAN)));
        assert!(!Predicate::Lt(Datum::Float8(2.0)).matches(&Datum::Float8(f64::NAN)));
    }

    #[test]
    fn like_prefix_and_in() {
        let text = Datum::Text("alphabet".into());
        assert!(Predicate::LikePrefix("alpha".into()).matches(&text));
        assert!(!Predicate::LikePrefix("beta".into()).matches(&text));
        assert!(Predicate::In(vec![int(1), Datum::Text("alphabet".into())]).matches(&text));
        assert!(!Predicate::In(vec![int(1)]).matches(&text));
        assert!(!Predicate::LikePrefix("a".into()).matches(&Datum::Null));
    }

    #[test]
    fn incompatible_types_are_not_answered() {
        let key = Key::of_datum(&Datum::Text("x".into())).expect("key");
        assert!(Predicate::Eq(int(1)).matches_key(&key).is_err());
    }
}
