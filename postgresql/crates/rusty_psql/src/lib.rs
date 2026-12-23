//! # `rusty_psql`
//!
//! The `psql`-compatible interactive terminal for Rusty PostgreSQL.
//!
//! The crate is split into small, independently testable pieces:
//!
//! * [`cli`] parses command-line options;
//! * [`catalog`] generates the SQL behind the catalog meta-commands;
//! * [`completion`] supplies Tab-completion candidates;
//! * [`conditional`] tracks `\if` blocks and evaluates their conditions;
//! * [`copy`] parses `\copy` and builds its `COPY` statement;
//! * [`edit`] builds the editor invocation used by `\e`;
//! * [`interrupt`] detects Ctrl-C during `\watch`;
//! * [`lineedit`] is the pure Emacs-style line editor;
//! * [`pager`] decides when output is paged and runs shell filters;
//! * [`pattern`] matches names for the catalog commands;
//! * [`terminal`] abstracts raw terminal I/O for the editor;
//! * [`split`] accumulates input lines until a SQL statement is complete,
//!   honouring quotes, dollar-quoting and comments;
//! * [`format`] renders query results as aligned, unaligned, CSV or expanded
//!   text;
//! * [`meta`] parses backslash meta-commands;
//! * [`password`] implements the password prompt and its echo control;
//! * [`variables`] performs psql-style `:name` substitution;
//! * [`prompt`] builds the interactive prompts;
//! * [`help`] holds the `\h` SQL help table and the grouped `\?` text;
//! * [`history`] appends input to `~/.psql_history`;
//! * [`error`] renders PostgreSQL-style error messages;
//! * [`session`] ties the connection, the terminal loop and meta-commands
//!   together.
//!
//! The binary is `psql` (`src/bin/psql.rs`).
//!
//! ## Limitations
//!
//! There is no line editing: arrow keys, `Ctrl-A`, history recall with the
//! up-arrow key and similar readline features are not implemented. History is
//! only written to `~/.psql_history`; it is never read back. Input is read a
//! line at a time from standard input.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod catalog;
pub mod cli;
pub mod completion;
pub mod conditional;
pub mod copy;
pub mod edit;
pub mod error;
pub mod format;
pub mod help;
pub mod history;
pub mod interrupt;
pub mod lineedit;
pub mod meta;
pub mod pager;
pub mod password;
pub mod pattern;
pub mod prompt;
pub mod session;
pub mod split;
pub mod terminal;
pub mod variables;
