//! The `pg_dump` binary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fs::File;
use std::io::{self, Write};
use std::process::ExitCode;

use rusty_client::{Client, ClientOptions};
use rusty_dump::archive;
use rusty_dump::cli::{DumpOptions, Format};
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, RenderOptions};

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
  -F, --format=FORMAT     output format: plain (p) or custom (c)
  -E, --encoding=ENCODING dump encoding written into the header
  -s, --schema-only       dump schema definitions only
  -a, --data-only         dump data only
  -t, --table=NAME        dump only matching tables (repeatable)
      --inserts           use INSERT instead of COPY
      --column-inserts    use INSERT with column names
      --on-conflict-do-nothing
                          add ON CONFLICT DO NOTHING to inserts
  -O, --no-owner          do not emit owner changes
  -x, --no-acl            do not emit privilege changes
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
    let mut client_options = ClientOptions::new(&params.user)
        .with_host(&params.host)
        .with_port(params.port)
        .with_database(&params.database)
        .with_application_name("pg_dump");
    if let Some(password) = &params.password {
        client_options = client_options.with_password(password);
    }
    if options.verbose {
        eprintln!("pg_dump: connected to database \"{}\"", params.database);
    }

    let mut client = Client::connect(client_options)?;
    if let Some(encoding) = &options.encoding {
        client.simple_query(&format!(
            "SET client_encoding = {}",
            rusty_dump::quote::quote_literal(encoding)
        ))?;
    }
    let mut snapshot = Snapshot::begin(client)?;
    let catalog = snapshot.discover()?;
    if options.verbose {
        eprintln!(
            "pg_dump: read {} relations, {} sequences, {} functions",
            catalog.relations.len(),
            catalog.sequences.len(),
            catalog.functions.len()
        );
    }

    let mut data = Vec::new();
    if !options.schema_only {
        for relation in &catalog.relations {
            if !relation.has_data()
                || !emit::matches_table(&options.tables, &relation.schema, &relation.name)
            {
                continue;
            }
            if let Some(table) = snapshot.copy_table(relation)? {
                if options.verbose {
                    eprintln!(
                        "pg_dump: read {} rows from \"{}\".\"{}\"",
                        table.rows.len(),
                        relation.schema,
                        relation.name
                    );
                }
                data.push(table);
            }
        }
    }
    snapshot.finish()?;

    let render = RenderOptions {
        schema_only: options.schema_only,
        data_only: options.data_only,
        inserts: options.inserts,
        column_inserts: options.column_inserts,
        on_conflict_do_nothing: options.on_conflict_do_nothing,
        no_owner: options.no_owner,
        no_acl: options.no_acl,
        clean: options.clean,
        if_exists: options.if_exists,
        create: options.create,
        tables: options.tables.clone(),
        encoding: options.encoding.clone(),
    };
    let dump = emit::plan(&catalog, &data, &render);

    let mut out: Box<dyn Write> = match &options.file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    };
    match options.format {
        Format::Plain => emit::write_plain(&mut out, &dump, &render)?,
        Format::Custom => {
            let archive = dump.to_archive();
            archive::write(&mut out, &archive)?;
        }
    }
    out.flush()?;
    Ok(())
}
