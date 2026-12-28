//! End-to-end tests for the virtual `information_schema` views.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_information_schema_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = AuthMethod::Trust;
        options.auth_host = AuthMethod::Trust;
        options.no_locale = true;
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        initialize(&options, &mut input, &mut out, &mut err).expect("initdb creates the cluster");
        Self { directory }
    }

    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn start_server(cluster: &Cluster) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").expect("ephemeral port");
    config
        .set("listen_addresses", "127.0.0.1")
        .expect("loopback");
    config
        .set("unix_socket_directories", "")
        .expect("no unix socket");
    config
        .set(
            "data_directory",
            cluster.path().to_str().expect("utf-8 path"),
        )
        .expect("data directory");
    config.set("log_statement", "none").expect("quiet logs");
    Server::start(config).expect("server starts")
}

fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new("postgres")
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options).expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn column(result: &QueryResult, column: usize) -> Vec<Option<String>> {
    (0..result.rows.len())
        .map(|row| text(result, row, column))
        .collect()
}

fn create_fixture(client: &mut Client) {
    let statements = [
        "CREATE TABLE parent (id int PRIMARY KEY, code text UNIQUE)",
        "CREATE TABLE child (id int PRIMARY KEY, pid int REFERENCES parent(id), amount int CHECK (amount > 0))",
        "CREATE TABLE other (a int, b int, CONSTRAINT uq_ab UNIQUE (a, b))",
        "CREATE TABLE cascade_child (id int PRIMARY KEY, pid int REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE)",
        "CREATE SEQUENCE seq1",
        "CREATE DOMAIN posint AS int CHECK (VALUE > 0)",
        "CREATE FUNCTION f1(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'",
        "CREATE TABLE log (v text)",
        "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (NEW.v); RETURN NEW; END $$",
        "CREATE TABLE trig_tbl (v text)",
        "CREATE TRIGGER trg BEFORE INSERT ON trig_tbl FOR EACH ROW EXECUTE FUNCTION trg_fn()",
        "CREATE TRIGGER trg_multi BEFORE UPDATE OR DELETE ON trig_tbl FOR EACH STATEMENT EXECUTE FUNCTION trg_fn()",
    ];
    for statement in statements {
        run(client, statement);
    }
}

#[test]
fn information_schema_constraint_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    create_fixture(&mut client);

    // table_constraints: child has a CHECK, a FOREIGN KEY and a PRIMARY KEY.
    let results = run(
        &mut client,
        "SELECT constraint_type FROM information_schema.table_constraints \
         WHERE table_schema = 'public' AND table_name = 'child' ORDER BY constraint_type",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![
            Some("CHECK".to_owned()),
            Some("FOREIGN KEY".to_owned()),
            Some("PRIMARY KEY".to_owned()),
        ]
    );

    // parent has a PRIMARY KEY and a UNIQUE constraint.
    let results = run(
        &mut client,
        "SELECT constraint_name, constraint_type, is_deferrable, initially_deferred, enforced \
         FROM information_schema.table_constraints \
         WHERE table_schema = 'public' AND table_name = 'parent' ORDER BY constraint_name",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("parent_code_key"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("UNIQUE"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("NO"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("NO"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("YES"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("parent_pkey"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("PRIMARY KEY"));

    // Named UNIQUE constraint on composite columns.
    let results = run(
        &mut client,
        "SELECT constraint_name, constraint_type FROM information_schema.table_constraints \
         WHERE table_schema = 'public' AND table_name = 'other'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("uq_ab"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("UNIQUE"));

    // key_column_usage: parent primary key column id at ordinal 1.
    let results = run(
        &mut client,
        "SELECT column_name, ordinal_position::text FROM information_schema.key_column_usage \
         WHERE table_schema = 'public' AND table_name = 'parent' \
           AND constraint_name = 'parent_pkey' ORDER BY ordinal_position",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("id"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));

    // key_column_usage: child foreign key column pid at ordinal 1, position 1
    // in the referenced unique constraint.
    let results = run(
        &mut client,
        "SELECT column_name, ordinal_position::text, position_in_unique_constraint::text \
         FROM information_schema.key_column_usage \
         WHERE table_schema = 'public' AND table_name = 'child' \
           AND constraint_name = 'child_pid_fkey' ORDER BY ordinal_position",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("pid"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1"));

    // key_column_usage: composite UNIQUE constraint columns a and b.
    let results = run(
        &mut client,
        "SELECT column_name, ordinal_position::text FROM information_schema.key_column_usage \
         WHERE table_schema = 'public' AND table_name = 'other' \
           AND constraint_name = 'uq_ab' ORDER BY ordinal_position",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("a".to_owned()), Some("b".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("1".to_owned()), Some("2".to_owned())]
    );

    // referential_constraints: default FK actions and referenced primary key.
    let results = run(
        &mut client,
        "SELECT constraint_name, unique_constraint_name, match_option, update_rule, delete_rule \
         FROM information_schema.referential_constraints \
         WHERE constraint_name = 'child_pid_fkey'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("child_pid_fkey"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("parent_pkey"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("NONE"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("NO ACTION"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("NO ACTION"));

    // referential_constraints: CASCADE actions.
    let results = run(
        &mut client,
        "SELECT update_rule, delete_rule FROM information_schema.referential_constraints \
         WHERE constraint_name = 'cascade_child_pid_fkey'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("CASCADE"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("CASCADE"));

    // check_constraints: table CHECK expression.
    let results = run(
        &mut client,
        "SELECT constraint_name, check_clause FROM information_schema.check_constraints \
         WHERE constraint_schema = 'public' AND constraint_name = 'child_amount_check'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("child_amount_check"));
    let clause = text(&results[0], 0, 1).unwrap_or_default();
    assert!(
        clause.contains("amount > 0"),
        "check clause was {clause:?}"
    );

    // check_constraints: domain CHECK expression is included as well.
    let results = run(
        &mut client,
        "SELECT check_clause FROM information_schema.check_constraints \
         WHERE constraint_schema = 'public' AND constraint_name = 'posint_check'",
    );
    assert_eq!(results[0].rows.len(), 1);
    // The deparser folds the `VALUE` keyword to lowercase in domain checks.
    let clause = text(&results[0], 0, 0).unwrap_or_default();
    assert!(clause.contains("value > 0"), "domain check was {clause:?}");

    // constraint_column_usage: foreign key references both child.pid and
    // parent.id.
    let results = run(
        &mut client,
        "SELECT table_name, column_name FROM information_schema.constraint_column_usage \
         WHERE constraint_name = 'child_pid_fkey' ORDER BY table_name, column_name",
    );
    assert_eq!(
        (0..results[0].rows.len())
            .map(|row| (
                text(&results[0], row, 0).unwrap_or_default(),
                text(&results[0], row, 1).unwrap_or_default(),
            ))
            .collect::<Vec<_>>(),
        vec![
            ("child".to_owned(), "pid".to_owned()),
            ("parent".to_owned(), "id".to_owned()),
        ]
    );

    // constraint_column_usage: composite UNIQUE constraint lists both columns.
    let results = run(
        &mut client,
        "SELECT table_name, column_name FROM information_schema.constraint_column_usage \
         WHERE constraint_name = 'uq_ab' ORDER BY column_name",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("other".to_owned()), Some("other".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("a".to_owned()), Some("b".to_owned())]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn information_schema_routine_trigger_sequence_and_domain_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    create_fixture(&mut client);

    // routines: the user SQL function appears with its return type and
    // language.
    let results = run(
        &mut client,
        "SELECT routine_name, routine_type, data_type, external_language \
         FROM information_schema.routines WHERE routine_name = 'f1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("FUNCTION"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("integer"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("sql"));

    // triggers: the row trigger on trig_tbl.
    let results = run(
        &mut client,
        "SELECT trigger_name, event_manipulation, action_timing, action_orientation, \
                event_object_table, action_statement, action_order::text \
         FROM information_schema.triggers WHERE trigger_name = 'trg'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("trg"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("INSERT"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("BEFORE"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("ROW"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("trig_tbl"));
    assert_eq!(
        text(&results[0], 0, 5).as_deref(),
        Some("EXECUTE FUNCTION trg_fn()")
    );
    assert_eq!(text(&results[0], 0, 6).as_deref(), Some("1"));

    // triggers: a trigger declared for UPDATE OR DELETE yields one row per
    // event.
    let results = run(
        &mut client,
        "SELECT event_manipulation, action_orientation, action_order::text \
         FROM information_schema.triggers \
         WHERE trigger_name = 'trg_multi' ORDER BY event_manipulation",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("DELETE"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("STATEMENT"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("UPDATE"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("STATEMENT"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("1"));

    // sequences: seq1 with bigint properties.
    let results = run(
        &mut client,
        "SELECT sequence_name, data_type, numeric_precision::text, \
                numeric_precision_radix::text, numeric_scale::text, start_value, \
                minimum_value, maximum_value, increment, cycle_option \
         FROM information_schema.sequences WHERE sequence_name = 'seq1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("seq1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("bigint"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("64"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 5).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 6).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 7).as_deref(), Some("9223372036854775807"));
    assert_eq!(text(&results[0], 0, 8).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 9).as_deref(), Some("NO"));

    // domains: posint is a domain over integer; regular tables are absent.
    let results = run(
        &mut client,
        "SELECT domain_name, data_type, domain_default, is_nullable \
         FROM information_schema.domains WHERE domain_name = 'posint'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("posint"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("integer"));
    assert!(text(&results[0], 0, 2).is_none());
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("YES"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM information_schema.domains \
         WHERE domain_name IN ('parent', 'child', 'other')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // The existing tables view keeps working alongside the new views.
    let results = run(
        &mut client,
        "SELECT table_schema, table_name, table_type \
         FROM information_schema.tables WHERE table_name = 'child'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("child"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("BASE TABLE"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
