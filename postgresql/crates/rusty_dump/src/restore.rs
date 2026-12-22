//! Reading the custom archive back as SQL, or restoring it through a client.

use std::io::Write;

use rusty_client::Client;

use crate::DumpError;
use crate::archive::{Archive, ArchiveEntry, DataBlock, EntryKind, Record};
use crate::emit::{self, entry_selected, qualified_matches};
use crate::quote::{quote_ident, quote_literal};

/// What a restore should include.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreSettings {
    /// Restrict to these tables or objects.
    pub tables: Vec<String>,
    /// Emit schema objects only.
    pub schema_only: bool,
    /// Emit data and sequence values only.
    pub data_only: bool,
    /// Leave out owner changes.
    pub no_owner: bool,
    /// Leave out privilege changes.
    pub no_acl: bool,
    /// Emit drop statements first.
    pub clean: bool,
    /// Add `IF EXISTS` to drop statements.
    pub if_exists: bool,
    /// Emit `CREATE DATABASE` and `\connect`.
    pub create: bool,
}

/// Writes an archive as plain SQL.
///
/// # Errors
///
/// Returns an error if `out` fails or the archive has no database name when
/// `--create` is requested.
pub fn restore_archive<W: Write>(
    out: &mut W,
    archive: &Archive,
    settings: &RestoreSettings,
) -> Result<(), DumpError> {
    let create = settings.create && !settings.data_only;
    if create {
        write_create_database(out, archive, settings)?;
        out.write_all(archive.meta.header.as_bytes())?;
    } else {
        out.write_all(archive.meta.header.as_bytes())?;
        if settings.clean {
            write_drops(out, archive, settings)?;
        }
    }
    for record in &archive.records {
        match record {
            Record::Entry(entry) => {
                if entry_wanted(entry, settings) {
                    out.write_all(entry.sql.as_bytes())?;
                }
            }
            Record::Data(block) => {
                if block_wanted(block, settings) {
                    write_data(out, block)?;
                }
            }
        }
    }
    Ok(())
}

fn write_create_database<W: Write>(
    out: &mut W,
    archive: &Archive,
    settings: &RestoreSettings,
) -> Result<(), DumpError> {
    if archive.meta.database.is_empty() {
        return Err(DumpError::InvalidOption(
            "the archive does not record a database name".to_owned(),
        ));
    }
    let quoted = quote_ident(&archive.meta.database);
    if settings.clean {
        if settings.if_exists {
            writeln!(out, "DROP DATABASE IF EXISTS {quoted};")?;
        } else {
            writeln!(out, "DROP DATABASE {quoted};")?;
        }
    }
    writeln!(
        out,
        "CREATE DATABASE {quoted} WITH TEMPLATE = template0 ENCODING = {};",
        quote_literal(&archive.meta.encoding)
    )?;
    if !settings.no_owner && !archive.meta.owner.is_empty() {
        writeln!(
            out,
            "ALTER DATABASE {quoted} OWNER TO {};",
            quote_ident(&archive.meta.owner)
        )?;
    }
    if !archive.meta.comment.is_empty() {
        writeln!(
            out,
            "COMMENT ON DATABASE {quoted} IS {};",
            quote_literal(&archive.meta.comment)
        )?;
    }
    if !settings.no_acl {
        emit::write_database_acl(out, &quoted, &archive.meta.acl)?;
    }
    writeln!(out, "\\connect {quoted}")?;
    Ok(())
}

fn write_drops<W: Write>(
    out: &mut W,
    archive: &Archive,
    settings: &RestoreSettings,
) -> Result<(), DumpError> {
    for record in archive.records.iter().rev() {
        let Record::Entry(entry) = record else {
            continue;
        };
        if !entry_wanted(entry, settings) {
            continue;
        }
        let drop = if settings.if_exists {
            entry.drop_if_exists.as_ref()
        } else {
            entry.drop.as_ref()
        };
        if let Some(drop) = drop {
            out.write_all(drop.as_bytes())?;
        }
    }
    Ok(())
}

fn write_data<W: Write>(out: &mut W, block: &DataBlock) -> Result<(), DumpError> {
    if block.sql.is_empty() {
        out.write_all(&block.data)?;
    } else {
        out.write_all(block.sql.as_bytes())?;
        out.write_all(&block.data)?;
        if !block.data.is_empty() && !block.data.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
        out.write_all(b"\\.\n")?;
    }
    Ok(())
}

fn entry_wanted(entry: &ArchiveEntry, settings: &RestoreSettings) -> bool {
    if settings.no_owner && entry.kind == EntryKind::Owner {
        return false;
    }
    if settings.no_acl && entry.kind == EntryKind::Acl {
        return false;
    }
    if settings.data_only {
        return matches!(entry.kind, EntryKind::SequenceValue | EntryKind::Refresh);
    }
    if settings.schema_only && matches!(entry.kind, EntryKind::SequenceValue | EntryKind::Refresh) {
        return false;
    }
    entry_selected(entry, &settings.tables)
}

fn block_wanted(block: &DataBlock, settings: &RestoreSettings) -> bool {
    !settings.schema_only && qualified_matches(&settings.tables, &block.table)
}

/// Writes the archive's table of contents.
///
/// # Errors
///
/// Returns an error if `out` fails.
pub fn write_listing<W: Write>(out: &mut W, archive: &Archive) -> Result<(), DumpError> {
    writeln!(out, ";")?;
    writeln!(out, "; Archive: Rusty custom format")?;
    writeln!(out, "; Database: {}", archive.meta.database)?;
    writeln!(out, "; Encoding: {}", archive.meta.encoding)?;
    writeln!(out, ";")?;
    for (index, record) in archive.records.iter().enumerate() {
        match record {
            Record::Entry(entry) => {
                writeln!(out, "{}; {} {}", index + 1, entry.kind.name(), entry.name)?;
            }
            Record::Data(block) => {
                writeln!(
                    out,
                    "{}; DATA {} ({} rows)",
                    index + 1,
                    block.table,
                    block.rows
                )?;
            }
        }
    }
    Ok(())
}

/// Restores an archive through an open client connection.
///
/// `COPY` blocks use the COPY sub-protocol and everything else runs through
/// the simple query protocol.
///
/// # Errors
///
/// Returns an error if the server rejects a statement, or if `--create` is
/// requested: creating and reconnecting to a database is only supported when
/// emitting SQL.
pub fn restore_through_client(
    client: &mut Client,
    archive: &Archive,
    settings: &RestoreSettings,
) -> Result<(), DumpError> {
    if settings.create && !settings.data_only {
        return Err(DumpError::Unsupported(
            "--create with a direct connection; emit SQL and run it with psql instead".to_owned(),
        ));
    }
    client.simple_query("SET standard_conforming_strings = on")?;
    client.simple_query("SET check_function_bodies = false")?;
    client.simple_query("SELECT pg_catalog.set_config('search_path', '', false)")?;
    if settings.clean {
        for record in archive.records.iter().rev() {
            let Record::Entry(entry) = record else {
                continue;
            };
            if !entry_wanted(entry, settings) {
                continue;
            }
            let drop = if settings.if_exists {
                entry.drop_if_exists.as_ref()
            } else {
                entry.drop.as_ref()
            };
            if let Some(drop) = drop {
                client.simple_query(drop)?;
            }
        }
    }
    for record in &archive.records {
        match record {
            Record::Entry(entry) => {
                if entry_wanted(entry, settings) {
                    client.simple_query(&entry.sql)?;
                }
            }
            Record::Data(block) => {
                if !block_wanted(block, settings) {
                    continue;
                }
                if block.sql.is_empty() {
                    let sql = std::str::from_utf8(&block.data).map_err(|_| {
                        DumpError::Unsupported(
                            "INSERT data is not valid UTF-8 for a direct restore".to_owned(),
                        )
                    })?;
                    client.simple_query(sql)?;
                } else {
                    client.copy_in(&block.sql, &block.data)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::ArchiveMeta;

    fn archive() -> Archive {
        Archive {
            meta: ArchiveMeta {
                database: "app".to_owned(),
                encoding: "UTF8".to_owned(),
                header: "SET client_encoding = 'UTF8';\n".to_owned(),
                owner: "postgres".to_owned(),
                acl: Vec::new(),
                comment: "the app database".to_owned(),
            },
            records: vec![
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Table,
                    name: "\"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE TABLE \"public\".\"users\" (\"id\" integer);\n".to_owned(),
                    drop: Some("DROP TABLE \"public\".\"users\";\n".to_owned()),
                    drop_if_exists: Some("DROP TABLE IF EXISTS \"public\".\"users\";\n".to_owned()),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Owner,
                    name: "OWNER \"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "ALTER TABLE \"public\".\"users\" OWNER TO \"alice\";\n".to_owned(),
                    drop: None,
                    drop_if_exists: None,
                }),
                Record::Data(DataBlock {
                    table: "\"public\".\"users\"".to_owned(),
                    sql: "COPY \"public\".\"users\" (\"id\") FROM stdin;\n".to_owned(),
                    rows: 2,
                    data: b"1\n2\n".to_vec(),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Table,
                    name: "\"public\".\"orders\"".to_owned(),
                    table: Some("\"public\".\"orders\"".to_owned()),
                    sql: "CREATE TABLE \"public\".\"orders\" (\"id\" integer);\n".to_owned(),
                    drop: Some("DROP TABLE \"public\".\"orders\";\n".to_owned()),
                    drop_if_exists: Some(
                        "DROP TABLE IF EXISTS \"public\".\"orders\";\n".to_owned(),
                    ),
                }),
                Record::Data(DataBlock {
                    table: "\"public\".\"orders\"".to_owned(),
                    sql: "COPY \"public\".\"orders\" (\"id\") FROM stdin;\n".to_owned(),
                    rows: 1,
                    data: b"3\n".to_vec(),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Refresh,
                    name: "\"public\".\"stats\"".to_owned(),
                    table: Some("\"public\".\"stats\"".to_owned()),
                    sql: "REFRESH MATERIALIZED VIEW \"public\".\"stats\";\n".to_owned(),
                    drop: None,
                    drop_if_exists: None,
                }),
            ],
        }
    }

    fn rendered(settings: &RestoreSettings) -> String {
        let mut out = Vec::new();
        restore_archive(&mut out, &archive(), settings).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn restores_everything_by_default() {
        let sql = rendered(&RestoreSettings::default());
        assert!(sql.starts_with("SET client_encoding"));
        assert!(sql.contains("CREATE TABLE \"public\".\"users\""));
        assert!(sql.contains("COPY \"public\".\"users\" (\"id\") FROM stdin;\n1\n2\n\\.\n"));
        assert!(sql.contains("CREATE TABLE \"public\".\"orders\""));
    }

    #[test]
    fn table_filter_keeps_one_table() {
        let sql = rendered(&RestoreSettings {
            tables: vec!["users".to_owned()],
            ..RestoreSettings::default()
        });
        assert!(sql.contains("\"public\".\"users\""));
        assert!(!sql.contains("\"public\".\"orders\""));
        assert!(!sql.contains("3\n\\.\n"));
    }

    #[test]
    fn schema_only_skips_data() {
        let sql = rendered(&RestoreSettings {
            schema_only: true,
            ..RestoreSettings::default()
        });
        assert!(!sql.contains("COPY "));
        assert!(!sql.contains("1\n2\n"));
        assert!(!sql.contains("REFRESH MATERIALIZED VIEW"));
        assert!(sql.contains("CREATE TABLE"));
    }

    #[test]
    fn data_only_skips_schema() {
        let sql = rendered(&RestoreSettings {
            data_only: true,
            ..RestoreSettings::default()
        });
        assert!(!sql.contains("CREATE TABLE"));
        assert!(sql.contains("COPY "));
        assert!(sql.contains("REFRESH MATERIALIZED VIEW \"public\".\"stats\";"));
    }

    #[test]
    fn no_owner_and_no_acl_filter_entries() {
        let sql = rendered(&RestoreSettings {
            no_owner: true,
            no_acl: true,
            ..RestoreSettings::default()
        });
        assert!(!sql.contains("OWNER TO"));
    }

    #[test]
    fn clean_emits_reverse_drops() {
        let sql = rendered(&RestoreSettings {
            clean: true,
            if_exists: true,
            ..RestoreSettings::default()
        });
        let orders = sql
            .find("DROP TABLE IF EXISTS \"public\".\"orders\"")
            .unwrap();
        let users = sql
            .find("DROP TABLE IF EXISTS \"public\".\"users\"")
            .unwrap();
        assert!(orders < users);
        assert!(users < sql.find("CREATE TABLE").unwrap());
    }

    #[test]
    fn create_emits_database_and_connect() {
        let sql = rendered(&RestoreSettings {
            create: true,
            ..RestoreSettings::default()
        });
        assert!(sql.contains("CREATE DATABASE \"app\""));
        assert!(sql.contains("ALTER DATABASE \"app\" OWNER TO \"postgres\";"));
        assert!(sql.contains("COMMENT ON DATABASE \"app\" IS 'the app database';"));
        assert!(sql.contains("\\connect \"app\""));
    }

    #[test]
    fn create_respects_no_owner() {
        let sql = rendered(&RestoreSettings {
            create: true,
            no_owner: true,
            ..RestoreSettings::default()
        });
        assert!(sql.contains("CREATE DATABASE \"app\""));
        assert!(!sql.contains("OWNER TO"));
    }

    #[test]
    fn listing_shows_entries_and_data() {
        let mut out = Vec::new();
        write_listing(&mut out, &archive()).unwrap();
        let listing = String::from_utf8(out).unwrap();
        assert!(listing.contains("; Database: app"));
        assert!(listing.contains("TABLE \"public\".\"users\""));
        assert!(listing.contains("DATA \"public\".\"users\" (2 rows)"));
    }
}
