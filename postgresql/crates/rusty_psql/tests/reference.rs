//! Optional integration test against a stock PostgreSQL server.
//!
//! Run with:
//!
//! ```text
//! RUSTY_REF_DSN=postgres://user:password@127.0.0.1:5432/postgres \
//!     cargo test -p rusty_psql --test reference -- --ignored
//! ```
//!
//! The DSN parser understands `postgres://user:password@host:port/database`
//! and `host:port`; percent escapes and query parameters are not decoded.

use rusty_client::{ClientOptions, SslMode};
use rusty_psql::session::{Session, SessionConfig, connect_client};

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
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn runs_a_query_through_a_session() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        return;
    };
    let options = options_from_dsn(&dsn).expect("RUSTY_REF_DSN must be a valid DSN");
    let (client, options) = connect_client(options, false).expect("connect to reference server");
    let mut session = Session::new(client, options, SessionConfig::default());
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert!(
        session
            .run_command("SELECT 1 AS one", &mut out, &mut err)
            .expect("run")
    );
    let text = String::from_utf8(out).expect("utf-8 output");
    assert!(text.contains("one"), "{text}");
    assert!(text.contains("(1 row)"), "{text}");
    assert!(err.is_empty());
}
