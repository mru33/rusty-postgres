//! Structured verification reports for every access method.
//!
//! Each access method exposes an `amcheck`-style method that returns a
//! [`CheckReport`] instead of stopping at the first error. A report carries the
//! number of pages and entries inspected and a list of [`CheckError`] values,
//! each with the block and, where known, the item number that violated an
//! invariant.

use crate::IndexError;

/// One verification error with its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckError {
    /// Block number, when the error belongs to one page.
    pub block: Option<u32>,
    /// Item number inside the block, when the error belongs to one item.
    pub item: Option<u32>,
    /// Human-readable description of the violated invariant.
    pub message: String,
}

impl CheckError {
    /// Creates an error with an explicit location.
    #[must_use]
    pub fn new(block: Option<u32>, item: Option<u32>, message: impl Into<String>) -> Self {
        Self {
            block,
            item,
            message: message.into(),
        }
    }

    /// Converts an [`IndexError`] into a check error, extracting a block or item
    /// number from the message when one is present.
    #[must_use]
    pub fn from_index_error(error: IndexError) -> Self {
        let message = error.to_string();
        let block = number_after(
            &message,
            &[
                "block ",
                "downlink in ",
                "GiST block ",
                "GiST leaf ",
                "GiST internal page ",
                "internal page ",
                "GIN posting page ",
                "GIN pending page ",
                "hash page ",
                "bucket ",
                "directory page ",
                "revmap page ",
                "BRIN summary block ",
                "BRIN revmap page ",
                "leaf ",
            ],
        );
        let item = number_after(&message, &["item "]);
        Self {
            block,
            item,
            message,
        }
    }
}

fn number_after(message: &str, prefixes: &[&str]) -> Option<u32> {
    for prefix in prefixes {
        if let Some(start) = message.find(prefix) {
            let rest = &message[start + prefix.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(value) = digits.parse() {
                return Some(value);
            }
        }
    }
    None
}

/// The result of an access-method verification pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckReport {
    /// Number of pages inspected.
    pub pages: u64,
    /// Number of index entries inspected.
    pub entries: u64,
    /// Every violated invariant, in discovery order.
    pub errors: Vec<CheckError>,
}

impl CheckReport {
    /// Creates an empty report.
    #[must_use]
    pub fn new(pages: u64, entries: u64) -> Self {
        Self {
            pages,
            entries,
            errors: Vec::new(),
        }
    }

    /// Returns `true` when no invariant was violated.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Appends one error.
    pub fn push(&mut self, error: CheckError) {
        self.errors.push(error);
    }

    /// Appends the error carried by a failed [`IndexError`].
    pub fn push_error(&mut self, error: IndexError) {
        self.push(CheckError::from_index_error(error));
    }
}

/// Reads every block and records each page-level failure in `report`.
///
/// This lets an access-method check report several damaged pages instead of
/// only the first one its structural validator reaches.
pub(crate) fn scan_page_errors(store: &mut crate::store::Store, report: &mut CheckReport) {
    for block in 1..store.nblocks() {
        if let Err(error) = store.read(block) {
            report.push(CheckError::new(Some(block), None, format!("{error}")));
        }
    }
}
