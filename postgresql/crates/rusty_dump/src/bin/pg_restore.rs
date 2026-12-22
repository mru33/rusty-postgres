//! The `pg_restore` binary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::process::ExitCode;

use rusty_client::{Client, ClientOptions};
use rusty_dump::archive;
use rusty_dump::cli::RestoreOptions;
use rusty_dump::restore::{self, RestoreSettings};

const HELP: &str = "\
Usage: pg_restore [OPTION]... [FILENAME]

pg_restore reads a Rusty custom archive (or plain SQL) and emits SQL or
restores it through a client connection.

Options:
  -l, --list               list the archive contents, then exit
  -t, --table=NAME         restore only matching tables (repeatable)
  -s, --schema-only        restore schema objects only
  -a, --data-only          restore data and sequence values only
  -c, --clean              emit drop statements first
      --if-exists          add IF EXISTS to drop statements
  -O, --no-owner           do not emit owner changes
  -x, --no-acl             do not emit privilege changes
  -C, --create             emit CREATE DATABASE and connect
  -f, --file=FILENAME      write SQL to a file (default: standard output)
  -d, --dbname=DBNAME      restore directly into this database
  -h, --host=HOSTNAME      database server host or socket directory
  -p, --port=PORT          database server port (default: 5432)
  -U, --username=USERNAME  database user name
      --help               show this help, then exit
      --version            output version information, then exit

A plain SQL dump is copied through when no filter is requested, so it can be
piped into psql.
";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match RestoreOptions::parse_from(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("pg_restore: error: {error}");
            eprintln!("Try \"pg_restore --help\" for more information.");
            return ExitCode::from(1);
        }
    };
    if options.help {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if options.version {
        println!(
            "pg_restore (Rusty PostgreSQL) {}",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pg_restore: error: {error}");
            ExitCode::from(1)
        }
    }
}

fn run(options: &RestoreOptions) -> Result<(), Box<dyn std::error::Error>> {
    let input = read_input(options)?;
    let settings = RestoreSettings {
        tables: options.tables.clone(),
        schema_only: options.schema_only,
        data_only: options.data_only,
        no_owner: options.no_owner,
        no_acl: options.no_acl,
        clean: options.clean,
        if_exists: options.if_exists,
        create: options.create,
    };

    if !archive::is_archive(&input) {
        if options.list {
            return Err("--list requires a custom archive".into());
        }
        if !options.tables.is_empty() {
            return Err("--table filtering requires a custom archive".into());
        }
        if options.connection.database.is_some() {
            return Err(
                "plain SQL input cannot be restored with --dbname; pipe it into psql".into(),
            );
        }
        let mut out = output(options)?;
        out.write_all(&input)?;
        out.flush()?;
        return Ok(());
    }

    let archive = archive::read(&mut input.as_slice())?;
    if options.list {
        let mut out = output(options)?;
        restore::write_listing(&mut out, &archive)?;
        out.flush()?;
        return Ok(());
    }

    if options.connection.database.is_some() {
        let params = options.connection.resolve(|name| std::env::var(name).ok());
        let mut client_options = ClientOptions::new(&params.user)
            .with_host(&params.host)
            .with_port(params.port)
            .with_database(&params.database)
            .with_application_name("pg_restore");
        if let Some(password) = &params.password {
            client_options = client_options.with_password(password);
        }
        let mut client = Client::connect(client_options)?;
        restore::restore_through_client(&mut client, &archive, &settings)?;
        client.close()?;
    } else {
        let mut out = output(options)?;
        restore::restore_archive(&mut out, &archive, &settings)?;
        out.flush()?;
    }
    Ok(())
}

fn read_input(options: &RestoreOptions) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    match options.input.as_deref() {
        None => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        Some(path) if path.as_os_str() == "-" => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        Some(path) => Ok(std::fs::read(path)?),
    }
}

fn output(options: &RestoreOptions) -> Result<Box<dyn Write>, Box<dyn std::error::Error>> {
    Ok(match &options.file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    })
}
