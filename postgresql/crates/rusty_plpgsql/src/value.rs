//! Runtime values held by PL/pgSQL variables.

use rusty_types::datum::Datum;

/// The value of a PL/pgSQL variable.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PlValue {
    /// A single SQL value.
    Scalar(Datum),
    /// A composite value: a record, row type or `%ROWTYPE` variable.
    Row(Row),
}

impl PlValue {
    /// Returns a null scalar.
    pub fn null() -> Self {
        Self::Scalar(Datum::Null)
    }

    /// Returns the scalar inside, or `NULL` for a record.
    pub fn as_datum(&self) -> Datum {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::Row(_) => Datum::Null,
        }
    }

    /// Returns `true` for a scalar null.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Scalar(Datum::Null))
    }
}

impl From<Datum> for PlValue {
    fn from(value: Datum) -> Self {
        Self::Scalar(value)
    }
}

/// An ordered set of named fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Row {
    /// Field names and values in column order.
    pub fields: Vec<(String, Datum)>,
}

impl Row {
    /// Builds a row from column names and values.
    ///
    /// Missing names are replaced with `f<index>`; extra names are ignored.
    pub fn from_row(columns: &[String], values: &[Datum]) -> Self {
        let fields = values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let name = columns
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| format!("f{}", index + 1));
                (name, value.clone())
            })
            .collect();
        Self { fields }
    }

    /// Looks a field up by name.
    pub fn get(&self, name: &str) -> Option<&Datum> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value)
    }

    /// Assigns a field by name, appending it when absent.
    pub fn set(&mut self, name: &str, value: Datum) {
        match self.fields.iter_mut().find(|(field, _)| field == name) {
            Some((_, slot)) => *slot = value,
            None => self.fields.push((name.to_owned(), value)),
        }
    }
}
