//! Optional differential test against the stock PostgreSQL reference.
//!
//! The catalog test is ignored by default. Point `RUSTY_REF_DSN` at a running
//! server, for example
//! `postgresql://postgres:postgres@127.0.0.1:5432/postgres`, and run
//! `cargo test -p rusty_dump --test reference -- --ignored`.

use rusty_client::{Client, ClientOptions};
use rusty_dump::discover::Snapshot;

/// Parses the subset of a libpq URI this test needs.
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
