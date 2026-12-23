//! The `pg_restore` binary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::ExitCode;

use rusty_client::{Client, ClientOptions};
use rusty_dump::DumpError;
use rusty_dump::archive;
use rusty_dump::cli::{ConnectionParams, RestoreOptions, lock_timeout_sql};
use rusty_dump::emit;
use rusty_dump::files;
use rusty_dump::filter;
use rusty_dump::list;
use rusty_dump::restore::{self, RestoreSettings};

const HELP: &str = "\
Usage: pg_restore [OPTION]... [FILENAME]

pg_restore reads a Rusty custom archive (or plain SQL) and emits SQL or
restores it through a client connection.

Options:
  -l, --list               list the archive contents, then exit
  -L, --use-list=FILE      restore only the TOC ids selected in FILE
  -t, --table=NAME         restore only matching tables (repeatable)
  -T, --exclude-table=NAME exclude matching tables (repeatable)
  -n, --schema=NAME        restore only matching schemas (repeatable)
  -N, --exclude-schema=NAME exclude matching schemas (repeatable)
      --exclude-table-data=NAME
                           exclude data for matching tables (repeatable)
      --strict-names       fail when a pattern matches nothing
      --section=SECTION    restore pre-data, data or post-data (repeatable)
      --role=ROLENAME      SET ROLE after connecting
  -j, --jobs=NUM           parallel restore workers (directory format)
  -1, --single-transaction restore as one transaction (with -c, drops roll back too)
  -s, --schema-only        restore schema objects only
  -a, --data-only          restore data and sequence values only
  -c, --clean              emit drop statements first
      --if-exists          add IF EXISTS to drop statements
  -O, --no-owner           do not emit owner changes
  -x, --no-acl             do not emit privilege changes
      --no-comments        do not restore comments
      --no-publications    do not restore publications
      --no-subscriptions   do not restore subscriptions
      --no-tablespaces     do not restore tablespace assignments
      --no-table-access-method  do not restore table access methods
      --no-security-labels do not restore security labels
      --serializable-deferrable  use a serializable, deferrable transaction
      --exit-on-error      stop at the first error (default: report all)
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
            if let Some(code) = error.sqlstate() {
                eprintln!("pg_restore: SQLSTATE {code}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(options: &RestoreOptions) -> Result<(), DumpError> {
    let filter_rules = filter::load_files(&options.filters)?;
    let mut settings = RestoreSettings {
        tables: options.tables.clone(),
        schemas: options.schemas.clone(),
        exclude_tables: options.exclude_tables.clone(),
        exclude_table_data: options.exclude_table_data.clone(),
        exclude_schemas: options.exclude_schemas.clone(),
        use_list: None,
        filter_rules,
        database: String::new(),
        sections: options.sections.clone(),
        schema_only: options.schema_only,
        data_only: options.data_only,
        no_owner: options.no_owner,
        no_acl: options.no_acl,
        no_comments: options.no_comments,
        no_publications: options.no_publications,
        no_subscriptions: options.no_subscriptions,
        no_tablespaces: options.no_tablespaces,
        no_table_access_method: options.no_table_access_method,
        no_security_labels: options.no_security_labels,
        serializable_deferrable: options.serializable_deferrable,
        no_data_for_failed_tables: options.no_data_for_failed_tables,
        exit_on_error: options.exit_on_error,
        clean: options.clean,
        if_exists: options.if_exists,
        create: options.create,
        single_transaction: options.single_transaction,
    };
    let use_ids = read_use_list(options)?;
    let input = read_input(options)?;

    if let Input::Directory(path) = &input {
        let toc = files::read_directory_toc(path)?;
        settings.database = toc.meta.database.clone();
        if let Some(ids) = &use_ids {
            list::validate_ids(ids, toc.records.len())
                .map_err(|error| DumpError::InvalidOption(error.to_string()))?;
            settings.use_list = Some(ids.clone());
        }
        if options.list {
            let mut out = output(options)?;
            restore::write_listing(&mut out, &toc)?;
            out.flush()?;
            return Ok(());
        }
        if options.strict_names {
            let archive = files::read_directory_toc(path)?;
            emit::check_strict_names_archive_ex(
                &archive,
                &options.tables,
                &options.schemas,
                &options.exclude_tables,
                &options.exclude_schemas,
                &options.exclude_table_data,
            )?;
        }
        if options.connection.database.is_some() {
            if options.create {
                return Err(DumpError::Unsupported(
                    "--create with --dbname; emit SQL instead".to_owned(),
                ));
            }
            let params = options.connection.resolve(|name| std::env::var(name).ok());
            restore::restore_directory(path, &settings, options.jobs.max(1), || {
                let mut client = Client::connect(client_options(&params))
                    .map_err(rusty_dump::DumpError::from)?;
                apply_session_options(&mut client, &params, options)?;
                Ok(client)
            })?;
            return Ok(());
        }
        let files = files::read_directory(path)?;
        let mut out = output(options)?;
        restore::restore_archive(&mut out, &files.archive, &settings)?;
        out.flush()?;
        return Ok(());
    }

    let Input::Bytes(input) = input else {
        unreachable!()
    };

    let plain = !archive::is_archive(&input) && !files::is_tar(&input);
    if plain {
        if options.list {
            return Err(DumpError::InvalidOption(
                "--list requires an archive".to_owned(),
            ));
        }
        if use_ids.is_some() {
            return Err(DumpError::InvalidOption(
                "--use-list requires an archive".to_owned(),
            ));
        }
        if !options.tables.is_empty()
            || !options.schemas.is_empty()
            || !options.sections.is_empty()
            || !options.filters.is_empty()
        {
            return Err(DumpError::InvalidOption(
                "--table, --schema, --section and --filter filtering require an archive".to_owned(),
            ));
        }
        if options.connection.database.is_some() {
            return Err(DumpError::Unsupported(
                "plain SQL input with --dbname; pipe it into psql".to_owned(),
            ));
        }
        let mut out = output(options)?;
        out.write_all(&input)?;
        out.flush()?;
        return Ok(());
    }

    let files = if files::is_tar(&input) {
        files::read_tar(input.as_slice())?
    } else {
        let archive = archive::read(&mut input.as_slice())?;
        files::ArchiveFiles {
            archive,
            data: Vec::new(),
        }
    };
    let archive = files.archive;
    settings.database = archive.meta.database.clone();
    if let Some(ids) = &use_ids {
        list::validate_ids(ids, archive.records.len())
            .map_err(|error| DumpError::InvalidOption(error.to_string()))?;
        settings.use_list = Some(ids.clone());
    }

    if options.list {
        let mut out = output(options)?;
        restore::write_listing(&mut out, &archive)?;
        out.flush()?;
        return Ok(());
    }
    if options.strict_names {
        emit::check_strict_names_archive(&archive, &options.tables, &options.schemas)?;
    }

    if options.connection.database.is_some() {
        let params = options.connection.resolve(|name| std::env::var(name).ok());
        if options.jobs > 1 {
            restore::restore_archive_parallel(&archive, &settings, options.jobs, || {
                let mut client =
                    Client::connect(client_options(&params)).map_err(DumpError::from)?;
                apply_session_options(&mut client, &params, options)?;
                Ok(client)
            })?;
        } else {
            let mut client = Client::connect(client_options(&params))?;
            apply_session_options(&mut client, &params, options)?;
            restore::restore_through_client(&mut client, &archive, &settings)?;
            client.close()?;
        }
    } else {
        let mut out = output(options)?;
        restore::restore_archive(&mut out, &archive, &settings)?;
        out.flush()?;
    }
    Ok(())
}

fn client_options(params: &ConnectionParams) -> ClientOptions {
    let mut options = ClientOptions::new(&params.user)
        .with_host(&params.host)
        .with_port(params.port)
        .with_database(&params.database)
        .with_application_name("pg_restore");
    if let Some(password) = &params.password {
        options = options.with_password(password);
    }
    options
}

enum Input {
    Bytes(Vec<u8>),
    Directory(std::path::PathBuf),
}

fn read_input(options: &RestoreOptions) -> Result<Input, DumpError> {
    match options.input.as_deref() {
        None => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            Ok(Input::Bytes(bytes))
        }
        Some(path) if path.as_os_str() == "-" => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes)?;
            Ok(Input::Bytes(bytes))
        }
        Some(path) if path.is_dir() => Ok(Input::Directory(path.to_path_buf())),
        Some(path) => Ok(Input::Bytes(std::fs::read(path)?)),
    }
}

fn apply_session_options(
    client: &mut Client,
    params: &ConnectionParams,
    options: &RestoreOptions,
) -> Result<(), DumpError> {
    if let Some(sql) = params.role_sql() {
        client.simple_query(&sql)?;
    }
    if let Some(timeout) = &options.lock_wait_timeout {
        client.simple_query(&lock_timeout_sql(timeout))?;
    }
    Ok(())
}

fn read_use_list(options: &RestoreOptions) -> Result<Option<BTreeSet<u32>>, DumpError> {
    let Some(path) = &options.use_list else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(path)?;
    let entries =
        list::parse_list(&text).map_err(|error| DumpError::InvalidOption(error.to_string()))?;
    Ok(Some(list::selected_ids(&entries)))
}

fn output(options: &RestoreOptions) -> Result<Box<dyn Write>, DumpError> {
    Ok(match &options.file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    })
}
