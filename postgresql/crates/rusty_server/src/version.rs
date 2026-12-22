//! Version constants and PostgreSQL-shaped version strings.
//!
//! Clients and `psql` inspect the version through `--version`, the
//! `server_version` GUC and `SELECT version()`. Keeping the three in one place
//! makes the story consistent.

/// The PostgreSQL major version this server targets.
pub const PG_VERSION: &str = "18.0";

/// [`PG_VERSION`] as the integer PostgreSQL reports in `server_version_num`.
pub const PG_VERSION_NUM: i32 = 180_000;

/// [`PG_VERSION_NUM`] in the textual form used by the `server_version_num` GUC.
pub const PG_VERSION_NUM_TEXT: &str = "180000";

/// The version of this crate (Rusty PostgreSQL itself).
pub const RUSTY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns the line printed by `postgres --version`.
pub fn version_line() -> String {
    format!("postgres (PostgreSQL) {PG_VERSION} (Rusty PostgreSQL {RUSTY_VERSION})")
}

/// Returns the string produced by `SELECT version()`.
pub fn version_string() -> String {
    format!(
        "PostgreSQL {PG_VERSION} (Rusty PostgreSQL {RUSTY_VERSION}) on {}-{}, compiled by rustc",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}
