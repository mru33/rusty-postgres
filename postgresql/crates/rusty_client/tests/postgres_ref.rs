//! Optional integration test against a stock PostgreSQL server.
//!
//! Run with:
//!
//! ```text
//! RUSTY_REF_DSN=postgres://user:password@127.0.0.1:5432/postgres \
//!     cargo test -p rusty_client --test postgres_ref -- --ignored
//! ```
//!
//! The DSN parser here is deliberately small: it understands
//! `postgres://user:password@host:port/database` and `host:port`. Percent
//! escapes and query parameters are not decoded.

use rusty_client::{Client, ClientOptions, SslMode};

fn options_from_dsn(dsn: &str) -> Option<ClientOptions> {
    let dsn = dsn.trim();
    if let Some(rest) = dsn
        .strip_prefix("postgres://")
        .or_else(|| dsn.strip_prefix("postgresql://"))
    {
        let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "5432"));
        let database = tail.split('?').next().filter(|value| !value.is_empty());

        let mut options = ClientOptions::new(if user.is_empty() { "postgres" } else { user })
            .with_host(host)
            .with_port(port.parse().ok()?)
            .with_sslmode(SslMode::Disable);
        if !password.is_empty() {
            options = options.with_password(password);
        }
        if let Some(database) = database {
            options = options.with_database(database);
        }
        Some(options)
    } else {
        let (host, port) = dsn.rsplit_once(':').unwrap_or((dsn, "5432"));
        Some(
            ClientOptions::new("postgres")
                .with_host(host)
                .with_port(port.parse().ok()?)
                .with_sslmode(SslMode::Disable),
        )
    }
}

#[test]
fn parses_reference_dsn() {
    let options =
        options_from_dsn("postgres://alice:secret@db.example:6543/app").expect("valid DSN");
    assert_eq!(options.user, "alice");
    assert_eq!(options.host, "db.example");
    assert_eq!(options.port, 6543);
    assert_eq!(options.database.as_deref(), Some("app"));
    assert_eq!(options.password.as_deref(), Some("secret"));

    let options = options_from_dsn("127.0.0.1:5433").expect("valid DSN");
    assert_eq!(options.host, "127.0.0.1");
    assert_eq!(options.port, 5433);
    assert_eq!(options.sslmode, SslMode::Disable);
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn queries_a_stock_postgres_server() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        return;
    };
    let options = options_from_dsn(&dsn).expect("RUSTY_REF_DSN must be a valid DSN");
    let mut client = Client::connect(options).expect("connect to reference server");

    let results = client
        .simple_query("SELECT 1 AS one, NULL::text AS nothing")
        .expect("query");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    assert_eq!(results[0].columns[0].name, "one");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    assert_eq!(results[0].rows[0][1], None);

    let extended = client
        .execute("SELECT $1::int4 + 1", &[Some("41")])
        .expect("extended query");
    assert_eq!(extended.rows[0][0].as_deref(), Some(b"42".as_slice()));

    client.close().expect("close");
}
