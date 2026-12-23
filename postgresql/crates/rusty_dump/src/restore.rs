//! Reading the custom archive back as SQL, or restoring it through a client.

use std::io::Write;
use std::path::Path;

use rusty_client::Client;

use crate::DumpError;
use crate::archive::{Archive, ArchiveEntry, DataBlock, EntryKind, Record, Section};
use crate::emit::{self, entry_selected_filtered, qualified_matches, qualified_selected_full};
use crate::quote::{quote_ident, quote_literal};

/// What a restore should include.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreSettings {
    /// Restrict to these tables or objects.
    pub tables: Vec<String>,
    /// Restrict to these schemas.
    pub schemas: Vec<String>,
    /// Exclude these tables.
    pub exclude_tables: Vec<String>,
    /// Exclude data for these tables.
    pub exclude_table_data: Vec<String>,
    /// Exclude these schemas.
    pub exclude_schemas: Vec<String>,
    /// Restrict to the TOC ids selected by `--use-list`.
    pub use_list: Option<std::collections::BTreeSet<u32>>,
    /// Filter-file rules.
    pub filter_rules: Vec<crate::filter::FilterRule>,
    /// Database name used by database-qualified filter rules.
    pub database: String,
    /// Restrict to these restore sections.
    pub sections: Vec<Section>,
    /// Emit schema objects only.
    pub schema_only: bool,
    /// Emit data and sequence values only.
    pub data_only: bool,
    /// Leave out owner changes.
    pub no_owner: bool,
    /// Leave out privilege changes.
    pub no_acl: bool,
    /// Leave out comments.
    pub no_comments: bool,
    /// Leave out publications.
    pub no_publications: bool,
    /// Leave out subscriptions.
    pub no_subscriptions: bool,
    /// Leave out tablespace assignments.
    pub no_tablespaces: bool,
    /// Leave out table access method clauses.
    pub no_table_access_method: bool,
    /// Leave out security labels.
    pub no_security_labels: bool,
    /// Use a serializable, deferrable transaction for the restore.
    pub serializable_deferrable: bool,
    /// Skip data for tables whose creation failed.
    pub no_data_for_failed_tables: bool,
    /// Stop at the first restore error instead of reporting all of them.
    pub exit_on_error: bool,
    /// Emit drop statements first.
    pub clean: bool,
    /// Add `IF EXISTS` to drop statements.
    pub if_exists: bool,
    /// Emit `CREATE DATABASE` and `\connect`.
    pub create: bool,
    /// Wrap a client restore in one transaction.
    pub single_transaction: bool,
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
    for (index, record) in archive.records.iter().enumerate() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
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
    for (index, record) in archive.records.iter().enumerate().rev() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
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

/// The `BEGIN` statement used by a client restore.
pub fn begin_statement(serializable_deferrable: bool) -> &'static str {
    if serializable_deferrable {
        "BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE"
    } else {
        "BEGIN"
    }
}

fn record_wanted(id: usize, settings: &RestoreSettings) -> bool {
    match &settings.use_list {
        None => true,
        Some(ids) => u32::try_from(id).is_ok_and(|id| ids.contains(&id)),
    }
}

fn entry_wanted(entry: &ArchiveEntry, settings: &RestoreSettings) -> bool {
    if settings.no_owner && entry.kind == EntryKind::Owner {
        return false;
    }
    if settings.no_acl && entry.kind == EntryKind::Acl {
        return false;
    }
    if settings.no_comments && entry.kind == EntryKind::Comment {
        return false;
    }
    if settings.no_publications && entry.kind == EntryKind::Publication {
        return false;
    }
    if settings.no_subscriptions && entry.kind == EntryKind::Subscription {
        return false;
    }
    if settings.no_security_labels && entry.kind == EntryKind::SecurityLabel {
        return false;
    }
    if settings.no_tablespaces && is_tablespace_entry(entry) {
        return false;
    }
    if settings.no_table_access_method && is_access_method_entry(entry) {
        return false;
    }
    if !settings.sections.is_empty() && !settings.sections.contains(&entry.section) {
        return false;
    }
    if settings.data_only && entry.section != Section::Data {
        return false;
    }
    if settings.schema_only && entry.section == Section::Data {
        return false;
    }
    entry_selected_filtered(
        entry,
        &settings.tables,
        &settings.schemas,
        &settings.exclude_tables,
        &settings.exclude_schemas,
        &settings.filter_rules,
        &settings.database,
    )
}

fn is_tablespace_entry(entry: &ArchiveEntry) -> bool {
    let sql = entry.sql.trim_start().to_ascii_uppercase();
    sql.starts_with("CREATE TABLESPACE")
        || sql.starts_with("ALTER TABLESPACE")
        || sql.starts_with("DROP TABLESPACE")
}

fn is_access_method_entry(entry: &ArchiveEntry) -> bool {
    let sql = entry.sql.trim_start().to_ascii_uppercase();
    sql.starts_with("CREATE ACCESS METHOD")
        || sql.starts_with("ALTER ACCESS METHOD")
        || sql.starts_with("DROP ACCESS METHOD")
}

fn note_failed_table(entry: &ArchiveEntry, failed: &mut std::collections::BTreeSet<String>) {
    if entry.kind == EntryKind::Table {
        if let Some(table) = &entry.table {
            failed.insert(table.clone());
        }
    }
}

fn data_allowed(
    block: &DataBlock,
    settings: &RestoreSettings,
    failed: &std::collections::BTreeSet<String>,
) -> bool {
    if settings.no_data_for_failed_tables && failed.contains(&block.table) {
        return false;
    }
    block_wanted(block, settings)
}

fn run_entry(
    client: &mut Client,
    entry: &ArchiveEntry,
    strict: bool,
    errors: &mut Vec<String>,
    failed: &mut std::collections::BTreeSet<String>,
) -> Result<(), DumpError> {
    match client.simple_query(&entry.sql) {
        Ok(_) => Ok(()),
        Err(error) => {
            if strict {
                return Err(error.into());
            }
            note_failed_table(entry, failed);
            errors.push(error.to_string());
            Ok(())
        }
    }
}

fn block_wanted(block: &DataBlock, settings: &RestoreSettings) -> bool {
    if settings.schema_only {
        return false;
    }
    if !settings.sections.is_empty() && !settings.sections.contains(&Section::Data) {
        return false;
    }
    if !qualified_selected_full(
        &settings.tables,
        &settings.schemas,
        &settings.exclude_tables,
        &settings.exclude_schemas,
        &block.table,
    ) {
        return false;
    }
    if !settings.exclude_table_data.is_empty()
        && qualified_matches(&settings.exclude_table_data, &block.table)
    {
        return false;
    }
    let parts = crate::filter::split_qualified(&block.table);
    let schema = parts
        .first()
        .map(|part| part.trim_matches('"'))
        .unwrap_or("");
    let name = parts
        .get(1)
        .map(|part| part.trim_matches('"'))
        .unwrap_or("");
    for object in [
        crate::filter::FilterObject::Schema,
        crate::filter::FilterObject::Table,
        crate::filter::FilterObject::TableData,
    ] {
        if crate::filter::rule_decision(
            &settings.filter_rules,
            object,
            &settings.database,
            schema,
            name,
        ) == Some(false)
        {
            return false;
        }
    }
    true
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
    let mut section: Option<Section> = None;
    for (index, record) in archive.records.iter().enumerate() {
        let (record_section, kind, name) = match record {
            Record::Entry(entry) => (
                entry.section,
                entry.kind.name().to_owned(),
                entry.name.clone(),
            ),
            Record::Data(block) => (
                Section::Data,
                "DATA".to_owned(),
                format!("{} ({} rows)", block.table, block.rows),
            ),
        };
        if section != Some(record_section) {
            writeln!(out, ";")?;
            writeln!(out, "; Section: {}", record_section.name())?;
            section = Some(record_section);
        }
        writeln!(out, "{}; 0 0 {kind} {name} -", index + 1)?;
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
    prepare_client(client)?;
    if settings.single_transaction {
        client.simple_query(begin_statement(settings.serializable_deferrable))?;
    }
    let result = restore_archive_body(client, archive, settings);
    match result {
        Ok(()) => {
            if settings.single_transaction {
                client.simple_query("COMMIT")?;
            }
            Ok(())
        }
        Err(error) => {
            if settings.single_transaction {
                let _ = client.simple_query("ROLLBACK");
            }
            Err(error)
        }
    }
}

fn restore_archive_body(
    client: &mut Client,
    archive: &Archive,
    settings: &RestoreSettings,
) -> Result<(), DumpError> {
    let strict = settings.exit_on_error || settings.single_transaction;
    let mut errors = Vec::new();
    if settings.clean {
        for (index, record) in archive.records.iter().enumerate().rev() {
            if !record_wanted(index + 1, settings) {
                continue;
            }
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
                if let Err(error) = client.simple_query(drop) {
                    if strict {
                        return Err(error.into());
                    }
                    errors.push(error.to_string());
                }
            }
        }
    }
    let mut failed = std::collections::BTreeSet::new();
    for (index, record) in archive.records.iter().enumerate() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
        match record {
            Record::Entry(entry) => {
                if entry_wanted(entry, settings) {
                    run_entry(client, entry, strict, &mut errors, &mut failed)?;
                }
            }
            Record::Data(block) => {
                if !data_allowed(block, settings, &failed) {
                    continue;
                }
                let result: Result<(), DumpError> = if block.sql.is_empty() {
                    match std::str::from_utf8(&block.data) {
                        Ok(sql) => client
                            .simple_query(sql)
                            .map(|_| ())
                            .map_err(DumpError::from),
                        Err(_) => Err(DumpError::Unsupported(
                            "INSERT data is not valid UTF-8 for a direct restore".to_owned(),
                        )),
                    }
                } else {
                    client
                        .copy_in(&block.sql, &block.data)
                        .map(|_| ())
                        .map_err(DumpError::from)
                };
                if let Err(error) = result {
                    if strict {
                        return Err(error);
                    }
                    errors.push(error.to_string());
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(DumpError::RestoreErrors(errors))
    }
}

fn prepare_client(client: &mut Client) -> Result<(), DumpError> {
    client.simple_query("SET standard_conforming_strings = on")?;
    // Optional on servers that do not know the parameter.
    let _ = client.simple_query("SET check_function_bodies = false");
    client.simple_query("SET search_path = ''")?;
    Ok(())
}

/// Restores a directory archive through client connections.
///
/// The main connection restores catalog entries in order. Data files are
/// restored by `jobs` worker connections, each created by `connect`, and the
/// data-section SQL entries run after all data is loaded.
///
/// # Errors
///
/// Returns an error if a file is missing, a connection fails or the server
/// rejects a statement.
pub fn restore_directory<F>(
    path: &Path,
    settings: &RestoreSettings,
    jobs: usize,
    connect: F,
) -> Result<(), DumpError>
where
    F: Fn() -> Result<Client, DumpError> + Sync,
{
    let toc = std::fs::read(path.join(crate::files::TOC_NAME))?;
    let archive = crate::archive::read(&mut toc.as_slice())?;
    restore_with_workers(&archive, settings, jobs, connect, |ordinal, _block| {
        Ok(std::fs::read(path.join(format!("{ordinal}.dat")))?)
    })
}

/// Restores an in-memory archive through client connections.
///
/// Data blocks are restored by `jobs` worker connections, each created by
/// `connect`, and the data-section SQL entries run afterwards.
///
/// # Errors
///
/// Returns an error if a connection fails or the server rejects a statement.
pub fn restore_archive_parallel<F>(
    archive: &Archive,
    settings: &RestoreSettings,
    jobs: usize,
    connect: F,
) -> Result<(), DumpError>
where
    F: Fn() -> Result<Client, DumpError> + Sync,
{
    restore_with_workers(archive, settings, jobs, connect, |_ordinal, block| {
        Ok(block.data.clone())
    })
}

fn restore_with_workers<F, L>(
    archive: &Archive,
    settings: &RestoreSettings,
    jobs: usize,
    connect: F,
    load: L,
) -> Result<(), DumpError>
where
    F: Fn() -> Result<Client, DumpError> + Sync,
    L: Fn(u32, &DataBlock) -> Result<Vec<u8>, DumpError> + Sync,
{
    if settings.single_transaction && jobs > 1 {
        return Err(DumpError::Unsupported(
            "--single-transaction cannot be combined with parallel restore workers".to_owned(),
        ));
    }
    let mut main = connect()?;
    prepare_client(&mut main)?;
    if settings.single_transaction {
        main.simple_query(begin_statement(settings.serializable_deferrable))?;
    }
    let strict = settings.exit_on_error || settings.single_transaction;
    let mut errors = Vec::new();

    if settings.clean {
        for (index, record) in archive.records.iter().enumerate().rev() {
            if !record_wanted(index + 1, settings) {
                continue;
            }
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
                run_sql(&mut main, drop, strict, &mut errors)?;
            }
        }
    }

    let mut failed = std::collections::BTreeSet::new();
    for (index, record) in archive.records.iter().enumerate() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
        if let Record::Entry(entry) = record {
            if entry.section == Section::PreData && entry_wanted(entry, settings) {
                run_entry(&mut main, entry, strict, &mut errors, &mut failed)?;
            }
        }
    }

    let mut data_blocks = Vec::new();
    let mut ordinal = 0u32;
    for (index, record) in archive.records.iter().enumerate() {
        match record {
            Record::Data(block) => {
                ordinal += 1;
                if record_wanted(index + 1, settings) && data_allowed(block, settings, &failed) {
                    data_blocks.push((ordinal, block.clone()));
                }
            }
            Record::Entry(_) => {}
        }
    }

    let jobs = jobs.max(1);
    if jobs == 1 || data_blocks.len() <= 1 {
        for (ordinal, block) in &data_blocks {
            let result =
                load(*ordinal, block).and_then(|data| restore_data(&mut main, block, &data));
            collect_result(result, strict, &mut errors)?;
        }
    } else {
        let chunk = data_blocks.len().div_ceil(jobs).max(1);
        let chunks: Vec<Vec<(u32, DataBlock)>> = data_blocks
            .chunks(chunk)
            .map(|chunk| chunk.to_vec())
            .collect();
        std::thread::scope(|scope| -> Result<(), DumpError> {
            let connect = &connect;
            let load = &load;
            let mut handles = Vec::new();
            for chunk in chunks {
                handles.push(scope.spawn(move || -> Result<Vec<String>, DumpError> {
                    let mut client = connect()?;
                    prepare_client(&mut client)?;
                    let mut worker_errors = Vec::new();
                    for (ordinal, block) in &chunk {
                        let result = load(*ordinal, block)
                            .and_then(|data| restore_data(&mut client, block, &data));
                        collect_result(result, strict, &mut worker_errors)?;
                    }
                    client.close()?;
                    Ok(worker_errors)
                }));
            }
            for handle in handles {
                let worker_errors = handle.join().map_err(|_| {
                    DumpError::Unsupported("a restore worker panicked".to_owned())
                })??;
                errors.extend(worker_errors);
            }
            Ok(())
        })?;
    }

    for (index, record) in archive.records.iter().enumerate() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
        if let Record::Entry(entry) = record {
            if entry.section == Section::Data && entry_wanted(entry, settings) {
                run_sql(&mut main, &entry.sql, strict, &mut errors)?;
            }
        }
    }
    for (index, record) in archive.records.iter().enumerate() {
        if !record_wanted(index + 1, settings) {
            continue;
        }
        if let Record::Entry(entry) = record {
            if entry.section == Section::PostData && entry_wanted(entry, settings) {
                run_sql(&mut main, &entry.sql, strict, &mut errors)?;
            }
        }
    }
    if settings.single_transaction {
        main.simple_query("COMMIT")?;
    }
    main.close()?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(DumpError::RestoreErrors(errors))
    }
}

fn run_sql(
    client: &mut Client,
    sql: &str,
    strict: bool,
    errors: &mut Vec<String>,
) -> Result<(), DumpError> {
    match client.simple_query(sql) {
        Ok(_) => Ok(()),
        Err(error) => {
            if strict {
                Err(error.into())
            } else {
                errors.push(error.to_string());
                Ok(())
            }
        }
    }
}

fn collect_result(
    result: Result<(), DumpError>,
    strict: bool,
    errors: &mut Vec<String>,
) -> Result<(), DumpError> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            if strict {
                Err(error)
            } else {
                errors.push(error.to_string());
                Ok(())
            }
        }
    }
}

fn restore_data(client: &mut Client, block: &DataBlock, data: &[u8]) -> Result<(), DumpError> {
    if block.sql.is_empty() {
        let sql = std::str::from_utf8(data)
            .map_err(|_| DumpError::Unsupported("data file is not valid UTF-8".to_owned()))?;
        client.simple_query(sql)?;
    } else {
        client.copy_in(&block.sql, data)?;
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
                    section: Section::PreData,
                    name: "\"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE TABLE \"public\".\"users\" (\"id\" integer);\n".to_owned(),
                    drop: Some("DROP TABLE \"public\".\"users\";\n".to_owned()),
                    drop_if_exists: Some("DROP TABLE IF EXISTS \"public\".\"users\";\n".to_owned()),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Owner,
                    section: Section::PreData,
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
                    section: Section::PreData,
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
                    kind: EntryKind::Index,
                    section: Section::PostData,
                    name: "\"public\".\"users_id_idx\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE INDEX users_id_idx ON \"public\".\"users\" (\"id\");\n".to_owned(),
                    drop: Some("DROP INDEX \"public\".\"users_id_idx\";\n".to_owned()),
                    drop_if_exists: Some(
                        "DROP INDEX IF EXISTS \"public\".\"users_id_idx\";\n".to_owned(),
                    ),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Refresh,
                    section: Section::Data,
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
    fn use_list_restores_selected_record_ids() {
        let settings = RestoreSettings {
            use_list: Some(std::collections::BTreeSet::from([1, 3])),
            ..RestoreSettings::default()
        };
        let sql = rendered(&settings);
        assert!(sql.contains("CREATE TABLE \"public\".\"users\""));
        assert!(sql.contains("COPY \"public\".\"users\""));
        assert!(!sql.contains("\"public\".\"orders\""));
        assert!(!sql.contains("CREATE INDEX"));
        assert!(!sql.contains("REFRESH MATERIALIZED VIEW"));
    }

    #[test]
    fn list_output_roundtrips_through_parser() {
        let mut out = Vec::new();
        write_listing(&mut out, &archive()).unwrap();
        let text = String::from_utf8(out).unwrap();
        let mut again = Vec::new();
        write_listing(&mut again, &archive()).unwrap();
        assert_eq!(text, String::from_utf8(again).unwrap());
        let entries = crate::list::parse_list(&text).unwrap();
        let ids = crate::list::selected_ids(&entries);
        assert_eq!(ids, std::collections::BTreeSet::from([1, 2, 3, 4, 5, 6, 7]));
        let pre = text.find("; Section: pre-data").unwrap();
        let data = text.find("; Section: data").unwrap();
        let post = text.find("; Section: post-data").unwrap();
        assert!(pre < data);
        assert!(data < post);
    }

    #[test]
    fn tablespaces_access_methods_and_security_labels_can_be_filtered() {
        let mut archive = archive();
        for (kind, name, sql) in [
            (
                EntryKind::Other,
                "fast",
                "CREATE TABLESPACE fast LOCATION '/fast';\n",
            ),
            (
                EntryKind::Other,
                "am",
                "CREATE ACCESS METHOD am TYPE TABLE HANDLER h;\n",
            ),
            (
                EntryKind::SecurityLabel,
                "label",
                "SECURITY LABEL FOR selinux ON TABLE x IS 'y';\n",
            ),
        ] {
            archive.records.push(Record::Entry(ArchiveEntry {
                kind,
                section: Section::PreData,
                name: name.to_owned(),
                sql: sql.to_owned(),
                ..ArchiveEntry::default()
            }));
        }
        let mut out = Vec::new();
        restore_archive(
            &mut out,
            &archive,
            &RestoreSettings {
                no_tablespaces: true,
                no_table_access_method: true,
                no_security_labels: true,
                ..RestoreSettings::default()
            },
        )
        .unwrap();
        let sql = String::from_utf8(out).unwrap();
        assert!(!sql.contains("CREATE TABLESPACE"));
        assert!(!sql.contains("CREATE ACCESS METHOD"));
        assert!(!sql.contains("SECURITY LABEL"));
    }

    #[test]
    fn failed_table_data_is_suppressed() {
        let entry = ArchiveEntry {
            kind: EntryKind::Table,
            table: Some("\"public\".\"users\"".to_owned()),
            ..ArchiveEntry::default()
        };
        let mut failed = std::collections::BTreeSet::new();
        note_failed_table(&entry, &mut failed);
        assert!(failed.contains("\"public\".\"users\""));

        let block = DataBlock {
            table: "\"public\".\"users\"".to_owned(),
            sql: "COPY \"public\".\"users\" (\"id\") FROM stdin;\n".to_owned(),
            rows: 1,
            data: b"1\n".to_vec(),
        };
        let settings = RestoreSettings {
            no_data_for_failed_tables: true,
            ..RestoreSettings::default()
        };
        assert!(!data_allowed(&block, &settings, &failed));
        assert!(data_allowed(&block, &RestoreSettings::default(), &failed));
    }

    #[test]
    fn serializable_begin_is_deferrable() {
        assert_eq!(begin_statement(false), "BEGIN");
        assert_eq!(
            begin_statement(true),
            "BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE"
        );
    }

    #[test]
    fn collect_result_stops_or_accumulates() {
        let mut errors = Vec::new();
        collect_result(
            Err(DumpError::Unsupported("first".to_owned())),
            false,
            &mut errors,
        )
        .unwrap();
        collect_result(
            Err(DumpError::Unsupported("second".to_owned())),
            false,
            &mut errors,
        )
        .unwrap();
        assert_eq!(errors.len(), 2);
        assert!(
            collect_result(
                Err(DumpError::Unsupported("third".to_owned())),
                true,
                &mut errors
            )
            .is_err()
        );
    }

    #[test]
    fn comments_publications_and_subscriptions_can_be_filtered() {
        let mut archive = archive();
        for (kind, sql) in [
            (EntryKind::Comment, "COMMENT ON TABLE x IS 'x';\n"),
            (
                EntryKind::Publication,
                "CREATE PUBLICATION p FOR TABLE x;\n",
            ),
            (
                EntryKind::Subscription,
                "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p;\n",
            ),
        ] {
            archive.records.push(Record::Entry(ArchiveEntry {
                kind,
                section: Section::PostData,
                name: kind.name().to_owned(),
                sql: sql.to_owned(),
                ..ArchiveEntry::default()
            }));
        }
        let mut out = Vec::new();
        restore_archive(
            &mut out,
            &archive,
            &RestoreSettings {
                no_comments: true,
                no_publications: true,
                no_subscriptions: true,
                ..RestoreSettings::default()
            },
        )
        .unwrap();
        let sql = String::from_utf8(out).unwrap();
        assert!(!sql.contains("COMMENT ON"));
        assert!(!sql.contains("CREATE PUBLICATION"));
        assert!(!sql.contains("CREATE SUBSCRIPTION"));
    }

    #[test]
    fn clean_create_orders_drop_create_connect_restore() {
        let sql = rendered(&RestoreSettings {
            create: true,
            clean: true,
            if_exists: true,
            ..RestoreSettings::default()
        });
        let drop_database = sql.find("DROP DATABASE IF EXISTS \"app\"").unwrap();
        let create_database = sql.find("CREATE DATABASE \"app\"").unwrap();
        let connect = sql.find("\\connect \"app\"").unwrap();
        let restore_table = sql.find("CREATE TABLE").unwrap();
        assert!(drop_database < create_database);
        assert!(create_database < connect);
        assert!(connect < restore_table);
    }

    #[test]
    fn section_pre_data_only() {
        let sql = rendered(&RestoreSettings {
            sections: vec![Section::PreData],
            ..RestoreSettings::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"users\""));
        assert!(!sql.contains("COPY "));
        assert!(!sql.contains("CREATE INDEX"));
        assert!(!sql.contains("REFRESH MATERIALIZED VIEW"));
    }

    #[test]
    fn section_data_only() {
        let sql = rendered(&RestoreSettings {
            sections: vec![Section::Data],
            ..RestoreSettings::default()
        });
        assert!(!sql.contains("CREATE TABLE"));
        assert!(sql.contains("COPY "));
        assert!(sql.contains("REFRESH MATERIALIZED VIEW"));
        assert!(!sql.contains("CREATE INDEX"));
    }

    #[test]
    fn section_post_data_only() {
        let sql = rendered(&RestoreSettings {
            sections: vec![Section::PostData],
            ..RestoreSettings::default()
        });
        assert!(!sql.contains("CREATE TABLE"));
        assert!(!sql.contains("COPY "));
        assert!(sql.contains("CREATE INDEX users_id_idx"));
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
