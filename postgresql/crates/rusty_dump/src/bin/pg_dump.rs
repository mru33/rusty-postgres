//! The `pg_dump` binary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fs::File;
use std::io::{self, Write};
use std::process::ExitCode;

use rusty_client::{Client, ClientOptions};
use rusty_dump::DumpError;
use rusty_dump::archive;
use rusty_dump::cli::{ConnectionParams, DumpOptions, Format, lock_timeout_sql};
use rusty_dump::codec::ArchiveCodec;
use rusty_dump::diff;
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, RenderOptions};
use rusty_dump::files::{self, DirectoryDataWriter, TarDataWriter};
use rusty_dump::filter;
use rusty_dump::stream::{self, CustomWriter, DataMode, PlainWriter, TableSource};
use rusty_dump::tar;

const HELP: &str = "\
Usage: pg_dump [OPTION]... [DBNAME]

pg_dump backs up a Rusty PostgreSQL database as SQL or as a custom archive.

Connection options:
  -h, --host=HOSTNAME       database server host or socket directory
  -p, --port=PORT           database server port (default: 5432)
  -U, --username=USERNAME   database user name
  -d, --dbname=DBNAME       database name to connect to
      --help               show this help, then exit
      --version            output version information, then exit

Output options:
  -f, --file=FILENAME      output file (default: standard output)
  -F, --format=FORMAT     output format: plain (p), custom (c), tar (t)
                          or directory (d)
  -j, --jobs=NUM          parallel data workers (directory format)
  -E, --encoding=ENCODING dump encoding written into the header
  -s, --schema-only       dump schema definitions only
  -a, --data-only         dump data only
  -t, --table=NAME        dump only matching tables (repeatable)
  -T, --exclude-table=NAME  exclude matching tables (repeatable)
  -n, --schema=NAME       dump only matching schemas (repeatable)
  -N, --exclude-schema=NAME  exclude matching schemas (repeatable)
      --exclude-table-data=NAME
                          exclude data for matching tables (repeatable)
      --strict-names      fail when a pattern matches nothing
      --role=ROLENAME     SET ROLE after connecting
  -Z, --compress=0-9      compression level (custom format)
      --diff=FILE         compare with a previous plain dump
      --diff-mode=MODE    diff output: objects or sql
      --inserts           use INSERT instead of COPY
      --column-inserts    use INSERT with column names
      --on-conflict-do-nothing
                          add ON CONFLICT DO NOTHING to inserts
      --rows-per-insert=NROWS
                          rows per INSERT; implies --inserts
  -O, --no-owner          do not emit owner changes
  -x, --no-acl            do not emit privilege changes
      --no-tablespaces    do not emit tablespace assignments
      --no-table-access-method  do not emit table access methods
      --no-security-labels  do not emit security labels
      --serializable-deferrable  use a serializable, deferrable snapshot
  -c, --clean             emit drop statements first
      --if-exists         add IF EXISTS to drop statements
  -C, --create            emit CREATE DATABASE and connect
  -v, --verbose           report progress on standard error
";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match DumpOptions::parse_from(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("pg_dump: error: {error}");
            eprintln!("Try \"pg_dump --help\" for more information.");
            return ExitCode::from(1);
        }
    };
    if options.help {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if options.version {
        println!("pg_dump (Rusty PostgreSQL) {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pg_dump: error: {error}");
            ExitCode::from(1)
        }
    }
}

fn run(options: &DumpOptions) -> Result<(), Box<dyn std::error::Error>> {
    let params = options.connection.resolve(|name| std::env::var(name).ok());
    let mut client = Client::connect(client_options(&params, "pg_dump"))?;
    if let Some(sql) = params.role_sql() {
        client.simple_query(&sql)?;
    }
    if let Some(encoding) = &options.encoding {
        client.simple_query(&format!(
            "SET client_encoding = {}",
            rusty_dump::quote::quote_literal(encoding)
        ))?;
    }
    if options.verbose {
        eprintln!("pg_dump: connected to database \"{}\"", params.database);
    }
    if let Some(timeout) = &options.lock_wait_timeout {
        client.simple_query(&lock_timeout_sql(timeout))?;
    }

    let mut snapshot = if let Some(snapshot_id) = &options.snapshot {
        Snapshot::begin_in_with_snapshot(client, &params.database, snapshot_id)?
    } else if options.serializable_deferrable {
        Snapshot::begin_in_serializable(client, &params.database)?
    } else {
        Snapshot::begin_in(client, &params.database)?
    };
    let catalog = snapshot
        .discover()
        .map_err(|error| lock_context(error, options))?;
    if options.verbose {
        eprintln!(
            "pg_dump: read {} relations, {} sequences, {} functions",
            catalog.relations.len(),
            catalog.sequences.len(),
            catalog.functions.len()
        );
    }

    let filter_rules = filter::load_files(&options.filters)?;
    let render = RenderOptions {
        schema_only: options.schema_only || options.diff.is_some(),
        data_only: options.data_only,
        inserts: options.inserts,
        column_inserts: options.column_inserts,
        on_conflict_do_nothing: options.on_conflict_do_nothing,
        rows_per_insert: options.rows_per_insert,
        no_owner: options.no_owner,
        no_acl: options.no_acl,
        clean: options.clean,
        if_exists: options.if_exists,
        create: options.create,
        tables: options.tables.clone(),
        schemas: options.schemas.clone(),
        exclude_tables: options.exclude_tables.clone(),
        exclude_table_data: options.exclude_table_data.clone(),
        exclude_schemas: options.exclude_schemas.clone(),
        no_security_labels: options.no_security_labels,
        filter_rules,
        quote_all_identifiers: options.quote_all_identifiers,
        encoding: options.encoding.clone(),
    };
    let plan = emit::plan_dump(&catalog, &render);
    if options.strict_names {
        emit::check_strict_names_ex(
            &plan,
            &options.tables,
            &options.schemas,
            &options.exclude_tables,
            &options.exclude_schemas,
            &options.exclude_table_data,
        )?;
    }
    let mode = DataMode::from(&render);

    if let Some(diff_path) = &options.diff {
        let previous_sql = std::fs::read_to_string(diff_path)?;
        let mut current_sql = Vec::new();
        {
            let mut diff_render = render.clone();
            diff_render.create = false;
            diff_render.clean = false;
            let mut writer = PlainWriter::new(&mut current_sql, diff_render, Vec::new());
            stream::stream_dump(&plan, &mut snapshot, &mut writer, &mode)?;
        }
        let previous = diff::parse_plain_dump(&previous_sql);
        let current = diff::parse_plain_dump(&String::from_utf8_lossy(&current_sql));
        let object_diff = diff::diff_objects(&previous, &current);
        let mut out = open_output(options)?;
        diff::render_diff(
            &mut out,
            &previous,
            &current,
            &object_diff,
            options.diff_mode,
        )?;
        out.flush()?;
        snapshot.finish()?;
        return Ok(());
    }

    match options.format {
        Format::Plain => {
            let drops = plan.drops(options.if_exists).into_iter().cloned().collect();
            let mut writer = PlainWriter::new(open_output(options)?, render.clone(), drops);
            stream::stream_dump(&plan, &mut snapshot, &mut writer, &mode)?;
        }
        Format::Custom => {
            let mut writer = CustomWriter::with_codec(
                open_output(options)?,
                ArchiveCodec::from_level(options.compress),
            )?;
            stream::stream_dump(&plan, &mut snapshot, &mut writer, &mode)?;
        }
        Format::Tar => {
            let mut out = open_output(options)?;
            {
                let mut writer = TarDataWriter::new(&mut out);
                stream::stream_table_data(&plan, &mut snapshot, &mut writer, &mode)?;
            }
            let toc = plan.to_archive();
            let mut toc_bytes = Vec::new();
            archive::write(&mut toc_bytes, &toc)?;
            tar::write_member(&mut out, files::TOC_NAME, &toc_bytes)?;
            tar::finish(&mut out)?;
            out.flush()?;
        }
        Format::Directory => {
            let directory = options.file.clone().ok_or_else(|| {
                DumpError::InvalidOption("directory format needs --file".to_owned())
            })?;
            std::fs::create_dir_all(&directory)?;
            let toc = plan.to_archive();
            let mut toc_bytes = Vec::new();
            archive::write(&mut toc_bytes, &toc)?;
            std::fs::write(directory.join(files::TOC_NAME), toc_bytes)?;
            if options.jobs > 1 {
                dump_directory_parallel(
                    &mut snapshot,
                    &plan,
                    &directory,
                    options.jobs,
                    &params,
                    &mode,
                )?;
            } else {
                let mut writer = DirectoryDataWriter::new(directory.clone());
                stream::stream_table_data(&plan, &mut snapshot, &mut writer, &mode)?;
            }
        }
    }

    snapshot.finish()?;
    Ok(())
}

fn lock_context(error: DumpError, options: &DumpOptions) -> DumpError {
    if error.sqlstate() == Some("55P03") {
        if let Some(timeout) = &options.lock_wait_timeout {
            return DumpError::SqlState {
                code: "55P03",
                message: format!("could not acquire a lock within {timeout}: {error}"),
            };
        }
    }
    error
}

fn client_options(params: &ConnectionParams, application: &str) -> ClientOptions {
    let mut options = ClientOptions::new(&params.user)
        .with_host(&params.host)
        .with_port(params.port)
        .with_database(&params.database)
        .with_application_name(application);
    if let Some(password) = &params.password {
        options = options.with_password(password);
    }
    options
}

fn open_output(options: &DumpOptions) -> Result<Box<dyn Write>, Box<dyn std::error::Error>> {
    Ok(match &options.file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    })
}

fn dump_directory_parallel(
    snapshot: &mut Snapshot,
    plan: &emit::DumpPlan,
    directory: &std::path::Path,
    jobs: usize,
    params: &ConnectionParams,
    mode: &DataMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let specs: Vec<emit::DataSpec> = plan
        .data
        .iter()
        .filter_map(|item| match item {
            emit::DataItem::Table(spec) => Some(spec.clone()),
            emit::DataItem::Sql(_) => None,
        })
        .collect();
    if specs.is_empty() {
        return Ok(());
    }
    if !snapshot.supports_snapshot_export()? {
        eprintln!("pg_dump: pg_export_snapshot is unavailable; dumping data sequentially");
        let mut writer = DirectoryDataWriter::new(directory.to_path_buf());
        stream::stream_table_data(plan, snapshot, &mut writer, mode)?;
        return Ok(());
    }
    let snapshot_id = snapshot.export_snapshot()?;
    let chunks = stream::worker_chunks(&specs, jobs);

    std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        let mut handles = Vec::new();
        for (first, chunk) in chunks {
            let directory = directory.to_path_buf();
            let params = params.clone();
            let snapshot_id = snapshot_id.clone();
            let mode = *mode;
            handles.push(scope.spawn(move || -> Result<(), DumpError> {
                let mut client = Client::connect(client_options(&params, "pg_dump"))?;
                if let Some(sql) = params.role_sql() {
                    client.simple_query(&sql)?;
                }
                let mut worker = Snapshot::begin_with_snapshot(client, &snapshot_id)?;
                let mut writer = DirectoryDataWriter::with_first_ordinal(directory, first);
                for spec in &chunk {
                    worker.stream_table(spec, &mode, &mut writer)?;
                }
                worker.finish()
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| DumpError::Unsupported("a dump worker panicked".to_owned()))??;
        }
        Ok(())
    })?;
    Ok(())
}
