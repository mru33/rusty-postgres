//! Streaming dump output.
//!
//! [`stream_dump`] walks a [`DumpPlan`] and hands one record at a time to a
//! [`RecordWriter`]. Table rows are pulled from a [`TableSource`] and written
//! as they arrive; the only per-table buffering is the COPY payload that
//! `rusty_client` returns for one table, plus the buffer a custom-archive
//! writer needs to compute a record length and checksum.

use std::io::Write;

use rusty_client::Client;

use crate::DumpError;
use crate::archive::{Archive, ArchiveEntry, ArchiveMeta, ArchiveWriter, DataBlock, Record};
use crate::codec::ArchiveCodec;
use crate::copy;
use crate::emit::{DataItem, DataSpec, DumpPlan, RenderOptions};
use crate::quote::{comment_statement, quote_ident, quote_literal};

/// How table rows should be rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataMode {
    /// Use `INSERT` instead of `COPY`.
    pub inserts: bool,
    /// Include the column list in `INSERT`.
    pub column_inserts: bool,
    /// Add `ON CONFLICT DO NOTHING`.
    pub on_conflict_do_nothing: bool,
    /// Rows per multi-row `INSERT`; `None` writes one row per statement.
    pub rows_per_insert: Option<usize>,
}

impl From<&RenderOptions> for DataMode {
    fn from(options: &RenderOptions) -> Self {
        Self {
            inserts: options.inserts || options.column_inserts,
            column_inserts: options.column_inserts,
            on_conflict_do_nothing: options.on_conflict_do_nothing,
            rows_per_insert: options.rows_per_insert,
        }
    }
}

/// A destination for streamed dump records.
pub trait RecordWriter {
    /// Starts the dump with its metadata.
    fn begin(&mut self, meta: &ArchiveMeta) -> Result<(), DumpError>;
    /// Writes one catalog entry.
    fn entry(&mut self, entry: &ArchiveEntry) -> Result<(), DumpError>;
    /// Starts one table's data.
    ///
    /// `sql` is the `COPY ... FROM stdin` statement, or empty for `INSERT`
    /// data.
    fn begin_data(&mut self, table: &str, sql: &str) -> Result<(), DumpError>;
    /// Writes a chunk of the current table's data.
    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError>;
    /// Ends the current table's data.
    fn end_data(&mut self, rows: u64) -> Result<(), DumpError>;
    /// Finishes the dump.
    fn finish(&mut self) -> Result<(), DumpError>;
}

/// A source of table rows for [`stream_dump`].
pub trait TableSource {
    /// Streams one table into `writer`.
    fn stream_table(
        &mut self,
        spec: &DataSpec,
        mode: &DataMode,
        writer: &mut dyn RecordWriter,
    ) -> Result<(), DumpError>;
}

/// Writes a plan through `writer`, pulling table rows from `source`.
///
/// # Errors
///
/// Returns an error from the source, the writer or the underlying connection.
pub fn stream_dump(
    plan: &DumpPlan,
    source: &mut dyn TableSource,
    writer: &mut dyn RecordWriter,
    mode: &DataMode,
) -> Result<(), DumpError> {
    writer.begin(&plan.meta)?;
    for entry in &plan.pre_data {
        writer.entry(entry)?;
    }
    for item in &plan.data {
        match item {
            DataItem::Table(spec) => source.stream_table(spec, mode, writer)?,
            DataItem::Sql(entry) => writer.entry(entry)?,
        }
    }
    for entry in &plan.post_data {
        writer.entry(entry)?;
    }
    writer.finish()
}

/// Splits table specs into contiguous worker chunks.
///
/// Each chunk carries the ordinal of its first data file, so workers can write
/// numbered files in parallel without coordinating.
pub fn worker_chunks(specs: &[DataSpec], jobs: usize) -> Vec<(u32, Vec<DataSpec>)> {
    if specs.is_empty() {
        return Vec::new();
    }
    let jobs = jobs.max(1);
    let chunk = specs.len().div_ceil(jobs).max(1);
    specs
        .chunks(chunk)
        .enumerate()
        .map(|(index, slice)| ((index * chunk + 1) as u32, slice.to_vec()))
        .collect()
}

/// Streams only the table data of a plan, without its catalog entries.
///
/// Tar and directory writers use this because their catalog lives in
/// `toc.dat` while table payloads go to numbered data files.
///
/// # Errors
///
/// Returns an error from the source or the writer.
pub fn stream_table_data(
    plan: &DumpPlan,
    source: &mut dyn TableSource,
    writer: &mut dyn RecordWriter,
    mode: &DataMode,
) -> Result<(), DumpError> {
    for item in &plan.data {
        if let DataItem::Table(spec) = item {
            source.stream_table(spec, mode, writer)?;
        }
    }
    writer.finish()
}

/// [`TableSource`] over a live snapshot.
impl TableSource for crate::discover::Snapshot {
    fn stream_table(
        &mut self,
        spec: &DataSpec,
        mode: &DataMode,
        writer: &mut dyn RecordWriter,
    ) -> Result<(), DumpError> {
        if mode.inserts {
            let result = one_result(self.client(), &spec.select_sql)?;
            let columns = spec
                .columns
                .iter()
                .map(|column| quote_ident(column))
                .collect::<Vec<_>>();
            writer.begin_data(&spec.qualified, "")?;
            let type_oids = result
                .columns
                .iter()
                .map(|column| column.type_oid)
                .collect::<Vec<_>>();
            let mut rows = 0u64;
            let mut buffer = Vec::new();
            let per_insert = mode.rows_per_insert.unwrap_or(1).max(1);
            for chunk in result.rows.chunks(per_insert) {
                copy::write_insert_rows(
                    &mut buffer,
                    &spec.qualified,
                    mode.column_inserts.then_some(columns.as_slice()),
                    chunk,
                    &type_oids,
                    mode.on_conflict_do_nothing,
                );
                if buffer.len() >= 64 * 1024 {
                    writer.write_data(&buffer)?;
                    buffer.clear();
                }
                rows += chunk.len() as u64;
            }
            if !buffer.is_empty() {
                writer.write_data(&buffer)?;
            }
            writer.end_data(rows)?;
            return Ok(());
        }

        let copy = self.client().copy_out(&spec.copy_sql)?;
        writer.begin_data(&spec.qualified, &spec.copy_header)?;
        let mut rows = 0u64;
        let mut start = 0;
        for (index, byte) in copy.data.iter().enumerate() {
            if *byte == b'\n' {
                writer.write_data(&copy.data[start..=index])?;
                start = index + 1;
                rows += 1;
            }
        }
        if start < copy.data.len() {
            writer.write_data(&copy.data[start..])?;
        }
        writer.end_data(rows)
    }
}

fn one_result(client: &mut Client, sql: &str) -> Result<rusty_client::QueryResult, DumpError> {
    let results = client.simple_query(sql)?;
    results
        .into_iter()
        .last()
        .ok_or_else(|| DumpError::Catalog("query returned no result".to_owned()))
}

/// A [`RecordWriter`] that emits plain SQL immediately.
pub struct PlainWriter<W: Write> {
    out: W,
    options: RenderOptions,
    drops: Vec<ArchiveEntry>,
    copy_mode: bool,
    needs_newline: bool,
}

impl<W: Write> PlainWriter<W> {
    /// Creates a plain SQL writer.
    ///
    /// `drops` is in reverse restore order, as returned by
    /// [`DumpPlan::drops`].
    pub fn new(out: W, options: RenderOptions, drops: Vec<ArchiveEntry>) -> Self {
        Self {
            out,
            options,
            drops,
            copy_mode: false,
            needs_newline: false,
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.out
    }

    fn write_database(&mut self, meta: &ArchiveMeta) -> Result<(), DumpError> {
        let quoted = quote_ident(&meta.database);
        if self.options.clean {
            if self.options.if_exists {
                writeln!(self.out, "DROP DATABASE IF EXISTS {quoted};")?;
            } else {
                writeln!(self.out, "DROP DATABASE {quoted};")?;
            }
        }
        writeln!(
            self.out,
            "CREATE DATABASE {quoted} WITH TEMPLATE = template0 ENCODING = {};",
            quote_literal(&meta.encoding)
        )?;
        if !self.options.no_owner && !meta.owner.is_empty() {
            writeln!(
                self.out,
                "ALTER DATABASE {quoted} OWNER TO {};",
                quote_ident(&meta.owner)
            )?;
        }
        if !meta.comment.is_empty() {
            self.out.write_all(
                comment_statement(&format!("DATABASE {quoted}"), &meta.comment).as_bytes(),
            )?;
        }
        if !self.options.no_acl {
            crate::emit::write_database_acl(&mut self.out, &quoted, &meta.acl)?;
        }
        writeln!(self.out, "\\connect {quoted}")?;
        Ok(())
    }
}

impl<W: Write> RecordWriter for PlainWriter<W> {
    fn begin(&mut self, meta: &ArchiveMeta) -> Result<(), DumpError> {
        if self.options.create && !self.options.data_only {
            self.write_database(meta)?;
        }
        self.out.write_all(meta.header.as_bytes())?;
        if self.options.clean && (self.options.data_only || !self.options.create) {
            for entry in &self.drops {
                let drop = if self.options.if_exists {
                    entry.drop_if_exists.as_ref()
                } else {
                    entry.drop.as_ref()
                };
                if let Some(drop) = drop {
                    self.out.write_all(drop.as_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn entry(&mut self, entry: &ArchiveEntry) -> Result<(), DumpError> {
        self.out.write_all(entry.sql.as_bytes())?;
        Ok(())
    }

    fn begin_data(&mut self, _table: &str, sql: &str) -> Result<(), DumpError> {
        self.copy_mode = !sql.is_empty();
        self.needs_newline = false;
        if self.copy_mode {
            self.out.write_all(sql.as_bytes())?;
            if !sql.ends_with('\n') {
                self.out.write_all(b"\n")?;
            }
        }
        Ok(())
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError> {
        if let Some(last) = data.last() {
            self.needs_newline = *last != b'\n';
        }
        self.out.write_all(data)?;
        Ok(())
    }

    fn end_data(&mut self, _rows: u64) -> Result<(), DumpError> {
        if self.copy_mode {
            if self.needs_newline {
                self.out.write_all(b"\n")?;
            }
            self.out.write_all(b"\\.\n")?;
        }
        self.copy_mode = false;
        self.needs_newline = false;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DumpError> {
        self.out.flush()?;
        Ok(())
    }
}

/// A [`RecordWriter`] that writes the Rusty custom archive incrementally.
pub struct CustomWriter<W: Write> {
    writer: Option<ArchiveWriter<W>>,
    table: String,
    sql: String,
    pending: Vec<u8>,
}

impl<W: Write> CustomWriter<W> {
    /// Creates a custom archive writer with no compression.
    pub fn new(writer: W) -> Result<Self, DumpError> {
        Self::with_codec(writer, ArchiveCodec::None)
    }

    /// Creates a custom archive writer with a data-block codec.
    pub fn with_codec(writer: W, codec: ArchiveCodec) -> Result<Self, DumpError> {
        Ok(Self {
            writer: Some(ArchiveWriter::with_codec(writer, codec)?),
            table: String::new(),
            sql: String::new(),
            pending: Vec::new(),
        })
    }
}

impl<W: Write> RecordWriter for CustomWriter<W> {
    fn begin(&mut self, meta: &ArchiveMeta) -> Result<(), DumpError> {
        self.writer
            .as_mut()
            .ok_or_else(|| {
                DumpError::InvalidOption("archive writer is already finished".to_owned())
            })?
            .write_meta(meta)?;
        Ok(())
    }

    fn entry(&mut self, entry: &ArchiveEntry) -> Result<(), DumpError> {
        self.writer
            .as_mut()
            .ok_or_else(|| {
                DumpError::InvalidOption("archive writer is already finished".to_owned())
            })?
            .write_entry(entry)?;
        Ok(())
    }

    fn begin_data(&mut self, table: &str, sql: &str) -> Result<(), DumpError> {
        self.table = table.to_owned();
        self.sql = sql.to_owned();
        self.pending.clear();
        Ok(())
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError> {
        self.pending.extend_from_slice(data);
        Ok(())
    }

    fn end_data(&mut self, rows: u64) -> Result<(), DumpError> {
        let block = DataBlock {
            table: std::mem::take(&mut self.table),
            sql: std::mem::take(&mut self.sql),
            rows,
            data: std::mem::take(&mut self.pending),
        };
        self.writer
            .as_mut()
            .ok_or_else(|| {
                DumpError::InvalidOption("archive writer is already finished".to_owned())
            })?
            .write_data(&block)?;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DumpError> {
        if let Some(writer) = self.writer.take() {
            writer.finish()?;
        }
        Ok(())
    }
}

/// A [`RecordWriter`] that collects records into an [`Archive`], for tests and
/// callers that need the in-memory form.
#[derive(Debug, Default)]
pub struct ArchiveCollector {
    /// Collected archive.
    pub archive: Archive,
    table: String,
    sql: String,
    pending: Vec<u8>,
}

impl RecordWriter for ArchiveCollector {
    fn begin(&mut self, meta: &ArchiveMeta) -> Result<(), DumpError> {
        self.archive.meta = meta.clone();
        Ok(())
    }

    fn entry(&mut self, entry: &ArchiveEntry) -> Result<(), DumpError> {
        self.archive.records.push(Record::Entry(entry.clone()));
        Ok(())
    }

    fn begin_data(&mut self, table: &str, sql: &str) -> Result<(), DumpError> {
        self.table = table.to_owned();
        self.sql = sql.to_owned();
        self.pending.clear();
        Ok(())
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError> {
        self.pending.extend_from_slice(data);
        Ok(())
    }

    fn end_data(&mut self, rows: u64) -> Result<(), DumpError> {
        self.archive.records.push(Record::Data(DataBlock {
            table: std::mem::take(&mut self.table),
            sql: std::mem::take(&mut self.sql),
            rows,
            data: std::mem::take(&mut self.pending),
        }));
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DumpError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, Column, Database, Relation, RelationKind};
    use crate::discover::TableData;
    use crate::emit;

    fn catalog() -> Catalog {
        Catalog {
            database: Database {
                name: "app".to_owned(),
                encoding: "UTF8".to_owned(),
                owner: "owner".to_owned(),
                ..Database::default()
            },
            relations: vec![Relation {
                oid: 1,
                schema: "public".to_owned(),
                name: "t".to_owned(),
                owner: "owner".to_owned(),
                kind: RelationKind::Table,
                columns: vec![
                    Column {
                        name: "id".to_owned(),
                        type_name: "integer".to_owned(),
                        not_null: true,
                        ..Column::default()
                    },
                    Column {
                        name: "name".to_owned(),
                        type_name: "text".to_owned(),
                        ..Column::default()
                    },
                ],
                ..Relation::default()
            }],
            ..Catalog::default()
        }
    }

    fn table_data() -> TableData {
        TableData {
            schema: "public".to_owned(),
            table: "t".to_owned(),
            columns: vec!["id".to_owned(), "name".to_owned()],
            type_oids: vec![23, 25],
            rows: vec![
                vec![Some(b"1".to_vec()), Some(b"a\tb".to_vec())],
                vec![Some(b"2".to_vec()), None],
                vec![Some(b"3".to_vec()), Some(b"back\\slash".to_vec())],
            ],
        }
    }

    struct Rows {
        data: TableData,
    }

    impl TableSource for Rows {
        fn stream_table(
            &mut self,
            spec: &DataSpec,
            mode: &DataMode,
            writer: &mut dyn RecordWriter,
        ) -> Result<(), DumpError> {
            writer.begin_data(
                &spec.qualified,
                if mode.inserts { "" } else { &spec.copy_header },
            )?;
            let columns = spec
                .columns
                .iter()
                .map(|column| quote_ident(column))
                .collect::<Vec<_>>();
            let mut rows = 0;
            if mode.inserts {
                let per_insert = mode.rows_per_insert.unwrap_or(1).max(1);
                for chunk in self.data.rows.chunks(per_insert) {
                    let mut buffer = Vec::new();
                    copy::write_insert_rows(
                        &mut buffer,
                        &spec.qualified,
                        mode.column_inserts.then_some(columns.as_slice()),
                        chunk,
                        &self.data.type_oids,
                        mode.on_conflict_do_nothing,
                    );
                    writer.write_data(&buffer)?;
                    rows += chunk.len() as u64;
                }
            } else {
                for row in &self.data.rows {
                    let mut buffer = Vec::new();
                    copy::write_copy_row(&mut buffer, row);
                    writer.write_data(&buffer)?;
                    rows += 1;
                }
            }
            writer.end_data(rows)
        }
    }

    fn source() -> Rows {
        Rows { data: table_data() }
    }

    fn spec(name: &str) -> DataSpec {
        DataSpec {
            schema: "public".to_owned(),
            table: name.to_owned(),
            qualified: format!("\"public\".\"{name}\""),
            columns: vec!["id".to_owned()],
            select_sql: format!("SELECT \"id\" FROM ONLY \"public\".\"{name}\""),
            copy_sql: format!("COPY (SELECT \"id\" FROM ONLY \"public\".\"{name}\") TO STDOUT"),
            copy_header: format!("COPY \"public\".\"{name}\" (\"id\") FROM stdin;\n"),
        }
    }

    #[test]
    fn worker_chunks_cover_every_table_once() {
        let specs: Vec<DataSpec> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|name| spec(name))
            .collect();
        let chunks = worker_chunks(&specs, 2);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, 1);
        assert_eq!(chunks[0].1.len(), 3);
        assert_eq!(chunks[1].0, 4);
        assert_eq!(chunks[1].1.len(), 2);
        let mut names: Vec<String> = chunks
            .into_iter()
            .flat_map(|(_, chunk)| chunk.into_iter().map(|spec| spec.table))
            .collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c", "d", "e"]);
        assert!(worker_chunks(&[], 4).is_empty());
    }

    #[test]
    fn plain_streaming_matches_buffered_copy() {
        let options = RenderOptions::default();
        let dump = emit::plan(&catalog(), &[table_data()], &options);
        let mut expected = Vec::new();
        emit::write_plain(&mut expected, &dump, &options).unwrap();

        let plan = emit::plan_dump(&catalog(), &options);
        let drops = plan.drops(options.if_exists).into_iter().cloned().collect();
        let mut writer = PlainWriter::new(Vec::new(), options.clone(), drops);
        stream_dump(&plan, &mut source(), &mut writer, &DataMode::from(&options)).unwrap();
        assert_eq!(writer.into_inner(), expected);
    }

    #[test]
    fn plain_streaming_matches_buffered_multi_row_inserts() {
        let options = RenderOptions {
            inserts: true,
            rows_per_insert: Some(2),
            ..RenderOptions::default()
        };
        let dump = emit::plan(&catalog(), &[table_data()], &options);
        let mut expected = Vec::new();
        emit::write_plain(&mut expected, &dump, &options).unwrap();

        let plan = emit::plan_dump(&catalog(), &options);
        let mut writer = PlainWriter::new(Vec::new(), options.clone(), Vec::new());
        stream_dump(&plan, &mut source(), &mut writer, &DataMode::from(&options)).unwrap();
        assert_eq!(writer.into_inner(), expected);
    }

    #[test]
    fn plain_streaming_matches_buffered_inserts() {
        let options = RenderOptions {
            column_inserts: true,
            on_conflict_do_nothing: true,
            ..RenderOptions::default()
        };
        let dump = emit::plan(&catalog(), &[table_data()], &options);
        let mut expected = Vec::new();
        emit::write_plain(&mut expected, &dump, &options).unwrap();

        let plan = emit::plan_dump(&catalog(), &options);
        let mut writer = PlainWriter::new(Vec::new(), options.clone(), Vec::new());
        stream_dump(&plan, &mut source(), &mut writer, &DataMode::from(&options)).unwrap();
        assert_eq!(writer.into_inner(), expected);
    }

    #[test]
    fn collector_streaming_matches_buffered_archive() {
        let options = RenderOptions::default();
        let dump = emit::plan(&catalog(), &[table_data()], &options);
        let plan = emit::plan_dump(&catalog(), &options);
        let mut collector = ArchiveCollector::default();
        stream_dump(
            &plan,
            &mut source(),
            &mut collector,
            &DataMode::from(&options),
        )
        .unwrap();
        assert_eq!(collector.archive, dump.to_archive());
    }

    #[test]
    fn custom_streaming_writes_a_readable_archive() {
        let options = RenderOptions::default();
        let dump = emit::plan(&catalog(), &[table_data()], &options);
        let plan = emit::plan_dump(&catalog(), &options);
        let mut bytes = Vec::new();
        {
            let mut writer = CustomWriter::new(&mut bytes).unwrap();
            stream_dump(&plan, &mut source(), &mut writer, &DataMode::from(&options)).unwrap();
        }
        let archive = crate::archive::read(&mut bytes.as_slice()).unwrap();
        assert_eq!(archive, dump.to_archive());
    }

    #[test]
    fn copy_payload_can_be_split_across_chunks() {
        let options = RenderOptions::default();
        let plan = emit::plan_dump(&catalog(), &options);
        let mut collector = ArchiveCollector::default();
        struct Split;
        impl TableSource for Split {
            fn stream_table(
                &mut self,
                spec: &DataSpec,
                _mode: &DataMode,
                writer: &mut dyn RecordWriter,
            ) -> Result<(), DumpError> {
                writer.begin_data(&spec.qualified, &spec.copy_header)?;
                writer.write_data(b"1\t")?;
                writer.write_data(b"a\n")?;
                writer.end_data(1)
            }
        }
        stream_dump(&plan, &mut Split, &mut collector, &DataMode::default()).unwrap();
        let block = collector
            .archive
            .records
            .iter()
            .find_map(|record| match record {
                Record::Data(block) => Some(block),
                Record::Entry(_) => None,
            })
            .expect("expected a data record");
        assert_eq!(block.data, b"1\ta\n");
        assert_eq!(block.rows, 1);
    }
}
