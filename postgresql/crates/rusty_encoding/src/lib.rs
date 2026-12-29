//! Character encodings, collations, pattern matching and case conversion for
//! Rusty PostgreSQL.
//!
//! This crate is written with the Rust standard library only: no third-party
//! crates and no `unsafe` code.
//!
//! The main pieces are:
//!
//! - [`Encoding`] describes a client or database encoding and provides
//!   conversion to and from UTF-8, validity checks, length measurement,
//!   byte/character clipping and identifier truncation.
//! - [`Collation`] abstracts string comparison. [`C`], [`Posix`],
//!   [`DefaultCollation`] and [`CaseInsensitive`] are provided, and
//!   [`CollationRegistry`] resolves names the way `pg_collation` does.
//! - [`like`] and [`like_escape`] implement SQL `LIKE`/`ILIKE` matching with a
//!   linear dynamic program, so no pattern can cause catastrophic
//!   backtracking.
//! - [`lower`], [`upper`] and [`initcap`] provide case conversion, with
//!   locale-specific variants and full Unicode case folding.
//!
//! Comparisons use Unicode code points or case-folded forms. No Unicode
//! normalization (NFC/NFD) is performed implicitly, so canonically equivalent
//! strings that differ in composition are not treated as equal unless an
//! opt-in normalization wrapper such as [`Normalized`] is used.
//!
//! PostgreSQL's default collation is the database locale. Locale-backed
//! comparisons are available through [`LibcCollation`] (backed by
//! `rusty_sys`), while [`C`] remains the deterministic default here: it gives
//! the same ordering on every system and does not depend on installed locales.
//!
//! ```
//! use rusty_encoding::{Encoding, convert_from_utf8, convert_to_utf8};
//!
//! let bytes = convert_from_utf8("café", Encoding::Latin1).unwrap();
//! assert_eq!(bytes, b"caf\xe9");
//! assert_eq!(convert_to_utf8(&bytes, Encoding::Latin1).unwrap(), "café");
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod case;
mod case_tables;
mod collation;
mod encoding;
mod like;
mod mb_conv;
mod mb_tables;
mod normalization;
mod normalization_tables;
mod single_byte_tables;
mod text;

pub use case::{
    CaseLocale, case_fold, case_fold_eq, case_fold_normalized, initcap, lower, lower_in, upper,
    upper_in,
};
pub use collation::{
    C, CaseInsensitive, Collation, CollationRegistry, DefaultCollation, FullCaseInsensitive,
    LibcCollation, Normalized, Posix,
};
pub use encoding::{
    Encoding, EncodingError, MAX_IDENTIFIER_BYTES, NAMEDATALEN, char_length, char_length_in,
    client_to_server, clip_to_bytes, clip_to_chars, convert, convert_from_utf8, convert_to_utf8,
    is_valid, negotiate_client_encoding, octet_length, server_to_client, truncate_identifier,
};
pub use like::{like, like_escape};
pub use normalization::{NormalizationForm, Normalizer, is_normalized, normalize, normalize_eq};
pub use text::{
    damerau_levenshtein, difference, levenshtein, levenshtein_ins_del, levenshtein_with_costs,
    show_trgm, similarity, soundex, to_ascii, unaccent, word_similarity,
};
