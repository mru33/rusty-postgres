//! Optional integration test against a stock PostgreSQL server.
//!
//! Run with:
//!
//! ```text
//! RUSTY_REF_DSN=postgres://user:password@127.0.0.1:5432/postgres \
//!     cargo test -p rusty_bench --test postgres_ref -- --ignored
//! ```

use rusty_bench::dsn::Dsn;
use rusty_bench::storage;
use rusty_client::Client;

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a live PostgreSQL server"]
fn connects_and_measures_storage() {
    let raw = std::env::var("RUSTY_REF_DSN").expect("RUSTY_REF_DSN must be set");
    let dsn = Dsn::parse(&raw).expect("valid DSN");
    let mut client = Client::connect(dsn.to_client_options()).expect("connect");

    let results = client.simple_query("SELECT 1").expect("query");
    assert_eq!(
        results[0].rows[0][0].as_deref(),
        Some(b"1".as_slice()),
        "SELECT 1"
    );

    let databases = storage::database_sizes(&mut client, &[]).expect("database size");
    assert_eq!(databases.len(), 1);
    assert!(databases[0].bytes > 0);

    client.close().expect("close");
}
