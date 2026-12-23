//! Optional differential tests against the stock PostgreSQL reference.
//!
//! The catalog tests are ignored by default. Point `RUSTY_REF_DSN` at a
//! running server, for example
//! `postgresql://postgres:postgres@127.0.0.1:5432/postgres`, and run
//! `cargo test -p rusty_dump --test reference -- --ignored`.

use rusty_client::{Client, ClientOptions};
use rusty_dump::DumpError;
use rusty_dump::archive::{Archive, EntryKind, Record};
use rusty_dump::catalog::Catalog;
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, DataSpec, RenderOptions};
use rusty_dump::quote::quote_ident;
use rusty_dump::restore::{self, RestoreSettings};
use rusty_dump::stream::{self, ArchiveCollector, DataMode, RecordWriter, TableSource};

/// Parses the subset of a libpq URI these tests need.
fn parse_dsn(dsn: &str) -> ClientOptions {
    let rest = dsn
        .strip_prefix("postgresql://")
        .or_else(|| dsn.strip_prefix("postgres://"))
        .unwrap_or(dsn);
    let (authority, database) = match rest.split_once('/') {
        Some((authority, database)) => (authority, database),
        None => (rest, ""),
    };
    let database = database.split('?').next().unwrap_or("");

    let mut options = ClientOptions::default();
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    if let Some(userinfo) = userinfo {
        match userinfo.split_once(':') {
            Some((user, password)) => {
                options.user = user.to_owned();
                options.password = Some(password.to_owned());
            }
            None => options.user = userinfo.to_owned(),
        }
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            options.host = host.to_owned();
            if let Ok(port) = port.parse() {
                options.port = port;
            }
        }
        _ if !hostport.is_empty() => options.host = hostport.to_owned(),
        _ => {}
    }
    if !database.is_empty() {
        options.database = Some(database.to_owned());
    }
    options
}

#[test]
fn dsn_parsing_covers_the_connection_fields() {
    let options = parse_dsn("postgresql://alice:secret@db.example:6543/app");
    assert_eq!(options.user, "alice");
    assert_eq!(options.password.as_deref(), Some("secret"));
    assert_eq!(options.host, "db.example");
    assert_eq!(options.port, 6543);
    assert_eq!(options.database.as_deref(), Some("app"));
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at the PostgreSQL reference"]
fn discovers_the_reference_catalog() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        eprintln!("RUSTY_REF_DSN is not set; skipping");
        return;
    };
    let client = Client::connect(parse_dsn(&dsn)).expect("connect to the reference");
    let mut snapshot = Snapshot::begin(client).expect("begin snapshot");
    let catalog = snapshot.discover().expect("discover catalog");
    assert!(!catalog.database.name.is_empty());
    assert!(!catalog.database.encoding.is_empty());
    assert!(catalog.schemas.iter().any(|schema| schema.name == "public"));
    snapshot.finish().expect("commit");
}

/// A source that never produces rows; used for schema-only archives.
struct NoData;

impl TableSource for NoData {
    fn stream_table(
        &mut self,
        _spec: &DataSpec,
        _mode: &DataMode,
        _writer: &mut dyn RecordWriter,
    ) -> Result<(), DumpError> {
        Ok(())
    }
}

fn schema_only_archive(catalog: &Catalog, options: &RenderOptions) -> Archive {
    let plan = emit::plan_dump(catalog, options);
    let mut collector = ArchiveCollector::default();
    stream::stream_dump(&plan, &mut NoData, &mut collector, &DataMode::default())
        .expect("stream schema");
    collector.archive
}

fn normalize(sql: &str) -> Vec<String> {
    sql.lines()
        .filter(|line| {
            !line.starts_with("--") && !line.starts_with("SET ") && !line.trim().is_empty()
        })
        .map(|line| line.trim_end().to_owned())
        .collect()
}

fn schema_lines(catalog: &Catalog, options: &RenderOptions) -> Vec<String> {
    let dump = emit::plan(catalog, &[], options);
    let mut out = Vec::new();
    emit::write_plain(&mut out, &dump, options).expect("render schema");
    normalize(&String::from_utf8_lossy(&out))
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at the PostgreSQL reference"]
fn dumpall_globals_from_reference() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        eprintln!("RUSTY_REF_DSN is not set; skipping");
        return;
    };
    let options = parse_dsn(&dsn);
    let port = options.port.to_string();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_pg_dumpall"));
    command.args([
        "-h",
        &options.host,
        "-p",
        &port,
        "-U",
        &options.user,
        "--globals-only",
    ]);
    if let Some(password) = &options.password {
        command.env("PGPASSWORD", password);
    }
    let output = command.output().expect("run pg_dumpall");
    assert!(
        output.status.success(),
        "pg_dumpall failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("CREATE ROLE"));
    assert!(text.contains("ALTER DATABASE"));
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at the PostgreSQL reference"]
fn dump_restore_dump_matches() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        eprintln!("RUSTY_REF_DSN is not set; skipping");
        return;
    };
    let options = parse_dsn(&dsn);
    let target_name = format!("rusty_dump_roundtrip_{}", std::process::id());
    let target = quote_ident(&target_name);
    let render = RenderOptions {
        schema_only: true,
        no_owner: true,
        no_acl: true,
        ..RenderOptions::default()
    };

    let mut admin = Client::connect(options.clone()).expect("connect to the reference");
    let _ = admin.simple_query(&format!("DROP DATABASE IF EXISTS {target}"));
    admin
        .simple_query(&format!(
            "CREATE DATABASE {target} WITH TEMPLATE = template0"
        ))
        .expect("create target database");

    let source_client = Client::connect(options.clone()).expect("connect source");
    let mut source = Snapshot::begin(source_client).expect("begin source");
    let source_catalog = source.discover().expect("discover source");
    source.finish().expect("finish source");
    let expected = schema_lines(&source_catalog, &render);

    let mut archive = schema_only_archive(&source_catalog, &render);
    archive.records.retain(|record| match record {
        Record::Entry(entry) => !matches!(
            entry.kind,
            EntryKind::Subscription | EntryKind::SecurityLabel
        ),
        Record::Data(_) => true,
    });

    let mut target_options = options.clone();
    target_options.database = Some(target_name.clone());
    let mut target_client = Client::connect(target_options.clone()).expect("connect target");
    restore::restore_through_client(
        &mut target_client,
        &archive,
        &RestoreSettings {
            no_owner: true,
            no_acl: true,
            ..RestoreSettings::default()
        },
    )
    .expect("restore into target");
    target_client.close().expect("close target");

    let target_client = Client::connect(target_options).expect("connect target again");
    let mut target_snapshot = Snapshot::begin(target_client).expect("begin target");
    let target_catalog = target_snapshot.discover().expect("discover target");
    target_snapshot.finish().expect("finish target");
    let actual = schema_lines(&target_catalog, &render);

    let _ = admin.simple_query(&format!("DROP DATABASE IF EXISTS {target}"));
    assert_eq!(actual, expected, "schema differs after restore");
}
