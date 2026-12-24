//! PostgreSQL-dialect SQL front end for Rusty PostgreSQL.
//!
//! This crate implements the lexical and syntactic layers of the SQL pipeline:
//!
//! * [`lexer`] turns SQL text into tokens with byte [`Span`]s;
//! * [`ast`] defines the raw parse tree, mirroring PostgreSQL's pre-analysis
//!   tree (no type or name resolution);
//! * [`parser`] builds the tree with PostgreSQL expression precedence.
//!
//! The crate is deliberately dependency-free and uses only `std`. Every error
//! path returns a value describing the byte offset of the problem; arbitrary
//! input never causes a panic.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod ast;
pub mod deparse;
pub mod diagnostic;
pub mod jsonpath;
pub mod lexer;
pub mod parser;
pub mod span;

pub use deparse::{
    DeparseOptions, KeywordCase, QuoteIdentifiers, deparse_expr, deparse_statement,
    deparse_statements, roundtrip_ok,
};
pub use diagnostic::{Diagnostic, DiagnosticLevel, SpanLabel};
pub use parser::{ERROR_BUDGET, ParseError, ParseResult, parse_sql, parse_sql_recover};
pub use span::Span;
