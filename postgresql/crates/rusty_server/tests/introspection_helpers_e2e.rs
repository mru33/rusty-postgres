//! End-to-end tests for introspection helper functions and built-in views.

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
            "rusty_server_introspection_{}_{}",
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

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    if results.is_empty() || results[0].rows.is_empty() {
        return None;
    }
    text(&results[0], 0, 0)
}

fn column(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .filter_map(|row| text(&results[0], row, 0))
        .collect()
}

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .map(|row| {
            (0..results[0].rows[row].len())
                .map(|col| text(&results[0], row, col).unwrap_or_default())
                .collect()
        })
        .collect()
}

fn contains_any(rows: &[String], needle: &str) -> bool {
    rows.iter().any(|row| row.contains(needle))
}

#[test]
fn pg_config_function_and_view_report_build_configuration() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let config_rows = column(&mut client, "SELECT * FROM pg_config()");
    assert!(config_rows.len() >= 23, "rows: {}", config_rows.len());
    assert!(
        contains_any(&config_rows, "VERSION") && contains_any(&config_rows, "18"),
        "config rows: {config_rows:?}"
    );
    assert!(contains_any(&config_rows, "BINDIR"));

    let version = scalar(
        &mut client,
        "SELECT setting FROM pg_config WHERE name = 'VERSION'",
    )
    .expect("VERSION row");
    assert!(version.contains("PostgreSQL 18"), "version: {version}");
    let bindir = scalar(
        &mut client,
        "SELECT setting FROM pg_config WHERE name = 'BINDIR'",
    )
    .expect("BINDIR row");
    assert!(!bindir.is_empty());
    let view_count: i64 = scalar(&mut client, "SELECT count(*) FROM pg_config")
        .expect("count")
        .parse()
        .expect("integer");
    assert_eq!(view_count as usize, config_rows.len());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_control_functions_read_control_file() {
    let cluster = Cluster::new();
    let control_bytes =
        std::fs::read(cluster.path().join("global").join("pg_control")).expect("control file");
    let checkpoint_lsn = u64::from_le_bytes(control_bytes[16..24].try_into().expect("8 bytes"));
    let redo_lsn = u64::from_le_bytes(control_bytes[24..32].try_into().expect("8 bytes"));
    let timeline = u32::from_le_bytes(control_bytes[32..36].try_into().expect("4 bytes"));
    let wal_segment_size = u64::from_le_bytes(control_bytes[36..44].try_into().expect("8 bytes"));
    let system_identifier = u64::from_le_bytes(control_bytes[8..16].try_into().expect("8 bytes"));

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let system = row_texts(&mut client, "SELECT * FROM pg_control_system()");
    assert_eq!(system.len(), 1);
    assert!(
        system[0][0].contains(&system_identifier.to_string()),
        "system row: {:?}",
        system[0]
    );
    assert!(system[0][0].contains("1"), "control version present");
    assert!(
        scalar(&mut client, "SELECT pg_control_system()::text").is_some(),
        "scalar call returns a value"
    );

    let checkpoint = row_texts(&mut client, "SELECT * FROM pg_control_checkpoint()");
    assert_eq!(checkpoint.len(), 1);
    let checkpoint_text = &checkpoint[0][0];
    assert!(
        checkpoint_text.contains(&format_timeline_wal_file(timeline)),
        "checkpoint row: {checkpoint_text}"
    );
    assert!(checkpoint_text.contains(&timeline.to_string()));
    assert_eq!(checkpoint_lsn < u64::MAX, true);
    assert_eq!(redo_lsn < u64::MAX, true);

    let recovery = row_texts(&mut client, "SELECT * FROM pg_control_recovery()");
    assert_eq!(recovery.len(), 1);
    assert!(recovery[0][0].contains("0/0"));
    assert!(recovery[0][0].contains(&timeline.to_string()));

    let init = row_texts(&mut client, "SELECT * FROM pg_control_init()");
    assert_eq!(init.len(), 1);
    let init_text = &init[0][0];
    assert!(init_text.contains(&wal_segment_size.to_string()), "{init_text}");
    assert!(init_text.contains("8192"), "{init_text}");
    assert!(init_text.contains("63"), "{init_text}");

    // A missing data directory/control file is reported like a file error.
    let missing_cluster = Cluster::new();
    std::fs::remove_file(missing_cluster.path().join("global").join("pg_control"))
        .expect("remove control file");
    let missing_handle = start_server(&missing_cluster);
    let mut missing_client = connect(&missing_handle);
    let error = missing_client
        .simple_query("SELECT * FROM pg_control_system()")
        .expect_err("missing control file fails");
    assert_eq!(error.sqlstate(), Some("58P01"));
    assert!(error.to_string().contains("could not open file"));
    missing_client.close().expect("clean termination");
    missing_handle.shutdown();
    missing_handle.wait();

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

fn format_timeline_wal_file(timeline: u32) -> String {
    format!("{timeline:08X}0000000000000000")
}

#[test]
fn pg_stat_file_reports_metadata_missing_files_and_strictness() {
    let cluster = Cluster::new();
    std::fs::write(cluster.path().join("probe.txt"), "hello world").expect("probe");
    std::fs::create_dir(cluster.path().join("probe_dir")).expect("probe dir");
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = row_texts(&mut client, "SELECT * FROM pg_stat_file('probe.txt')");
    assert_eq!(rows.len(), 1);
    assert!(rows[0][0].starts_with("(11,"), "row: {:?}", rows[0]);
    assert!(rows[0][0].ends_with(",f)"), "row: {:?}", rows[0]);

    let dir_rows = row_texts(&mut client, "SELECT * FROM pg_stat_file('probe_dir')");
    assert_eq!(dir_rows.len(), 1);
    assert!(dir_rows[0][0].ends_with(",t)"), "row: {:?}", dir_rows[0]);

    // Size follows the actual file on disk.
    std::fs::write(cluster.path().join("probe.txt"), "hello world!").expect("probe update");
    let rows = row_texts(&mut client, "SELECT * FROM pg_stat_file('probe.txt')");
    assert!(rows[0][0].starts_with("(12,"), "row: {:?}", rows[0]);

    let error = client
        .simple_query("SELECT pg_stat_file('missing.txt')")
        .expect_err("missing file fails");
    assert_eq!(error.sqlstate(), Some("58P01"));
    assert!(error.to_string().contains("could not stat file"));
    assert!(error.to_string().contains("No such file or directory"));
    let error = client
        .simple_query("SELECT * FROM pg_stat_file('missing.txt')")
        .expect_err("missing file fails from FROM clause");
    assert_eq!(error.sqlstate(), Some("58P01"));

    assert_eq!(scalar(&mut client, "SELECT pg_stat_file('missing.txt', true)"), None);
    assert_eq!(
        row_texts(&mut client, "SELECT * FROM pg_stat_file('missing.txt', true)").len(),
        0
    );
    assert_eq!(scalar(&mut client, "SELECT pg_stat_file(NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT pg_stat_file('probe.txt', NULL)"),
        None
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn directory_listing_functions_read_cluster_directories() {
    let cluster = Cluster::new();
    let log_dir = cluster.path().join("log");
    std::fs::create_dir_all(&log_dir).expect("log dir");
    std::fs::write(log_dir.join("server.log"), "log").expect("log file");
    std::fs::write(log_dir.join(".hidden"), "hidden").expect("hidden file");
    std::fs::create_dir(log_dir.join("nested")).expect("nested dir");

    let archive_dir = cluster.path().join("pg_wal").join("archive_status");
    std::fs::create_dir_all(&archive_dir).expect("archive status dir");
    std::fs::write(archive_dir.join("000000010000000000000000.ready"), "ready")
        .expect("archive file");

    let map_dir = cluster.path().join("pg_logical").join("mappings");
    std::fs::create_dir_all(&map_dir).expect("map dir");
    std::fs::write(map_dir.join("map1"), "map").expect("map file");
    let snap_dir = cluster.path().join("pg_logical").join("snapshots");
    std::fs::create_dir_all(&snap_dir).expect("snap dir");
    std::fs::write(snap_dir.join("snap1"), "snap").expect("snap file");

    let summaries_dir = cluster.path().join("pg_wal").join("summaries");
    std::fs::create_dir_all(&summaries_dir).expect("summaries dir");
    std::fs::write(summaries_dir.join("sum1"), "sum").expect("summary file");

    let tmp_dir = cluster.path().join("base").join("pgsql_tmp");
    std::fs::create_dir_all(&tmp_dir).expect("tmp dir");
    std::fs::write(tmp_dir.join("tmp1"), "tmp").expect("tmp file");

    let slot_dir = cluster.path().join("pg_replslot").join("slot1");
    std::fs::create_dir_all(&slot_dir).expect("slot dir");
    std::fs::write(slot_dir.join("state"), "state").expect("slot file");

    let wal_entries: Vec<String> = std::fs::read_dir(cluster.path().join("pg_wal"))
        .expect("pg_wal")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.') && name.len() == 24)
        .collect();
    assert!(!wal_entries.is_empty(), "initdb creates the first WAL segment");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for wal_name in &wal_entries {
        assert_eq!(
            scalar(
                &mut client,
                &format!("SELECT '{wal_name}' = ANY(pg_ls_waldir())")
            )
            .as_deref(),
            Some("t"),
            "wal entry {wal_name}"
        );
    }
    assert_eq!(
        scalar(&mut client, "SELECT 'server.log' = ANY(pg_ls_logdir())").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT '.hidden' = ANY(pg_ls_logdir())").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '000000010000000000000000.ready' = ANY(pg_ls_archive_statusdir())"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'map1' = ANY(pg_ls_logicalmapdir())").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'snap1' = ANY(pg_ls_logicalsnapdir())").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'sum1' = ANY(pg_ls_summariesdir())").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'tmp1' = ANY(pg_ls_tmpdir())").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'tmp1' = ANY(pg_ls_tmpdir(1663))").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT 'state' = ANY(pg_ls_replslotdir('slot1'))"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_ls_replslotdir(NULL)"),
        None
    );
    assert_eq!(scalar(&mut client, "SELECT pg_ls_tmpdir(NULL)"), None);

    let error = client
        .simple_query("SELECT pg_ls_replslotdir('missing_slot')")
        .expect_err("missing replication slot fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("replication slot \"missing_slot\" does not exist"));

    let error = client
        .simple_query("SELECT pg_ls_tmpdir(999999)")
        .expect_err("unknown tablespace fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("tablespace with OID 999999 does not exist"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    // Missing optional directories produce empty sets, while required ones error.
    let fresh = Cluster::new();
    let fresh_handle = start_server(&fresh);
    let mut fresh_client = connect(&fresh_handle);
    assert_eq!(
        scalar(&mut fresh_client, "SELECT pg_ls_archive_statusdir()::text").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(&mut fresh_client, "SELECT pg_ls_summariesdir()::text").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(&mut fresh_client, "SELECT pg_ls_tmpdir()::text").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(&mut fresh_client, "SELECT pg_ls_tmpdir(1664)::text").as_deref(),
        Some("{}")
    );
    let error = fresh_client
        .simple_query("SELECT pg_ls_logicalmapdir()")
        .expect_err("missing logical map dir fails");
    assert_eq!(error.sqlstate(), Some("58P01"));
    let error = fresh_client
        .simple_query("SELECT pg_ls_logdir()")
        .expect_err("missing log dir fails");
    assert_eq!(error.sqlstate(), Some("58P01"));
    fresh_client.close().expect("clean termination");
    fresh_handle.shutdown();
    fresh_handle.wait();
}

#[test]
fn wal_file_name_helpers_round_trip_and_validate() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT pg_walfile_name('0/16B6C50')").as_deref(),
        Some("000000010000000000000001")
    );
    let offset_rows = row_texts(
        &mut client,
        "SELECT * FROM pg_walfile_name_offset('0/16B6C50')",
    );
    assert_eq!(offset_rows.len(), 1);
    assert_eq!(
        offset_rows[0][0],
        format!("(000000010000000000000001,{})", 0x016B_6C50 - 0x0100_0000)
    );

    // A WAL file name in the second log segment.
    assert_eq!(
        scalar(&mut client, "SELECT pg_walfile_name('1/0')").as_deref(),
        Some("000000010000000100000000")
    );
    let split = row_texts(
        &mut client,
        "SELECT * FROM pg_split_walfile_name('000000010000000100000000')",
    );
    assert_eq!(split.len(), 1);
    assert_eq!(split[0][0], "(256,1)");

    let split_first = row_texts(
        &mut client,
        "SELECT * FROM pg_split_walfile_name('000000010000000000000001')",
    );
    assert_eq!(split_first[0][0], "(1,1)");

    // Lowercase hex digits are accepted and uppercased, like PostgreSQL.
    let split_lower = row_texts(
        &mut client,
        "SELECT * FROM pg_split_walfile_name('00000001000000000000000a')",
    );
    assert_eq!(split_lower[0][0], "(10,1)");

    // Timeline ID is parsed from the first eight hex digits.
    let split_timeline = row_texts(
        &mut client,
        "SELECT * FROM pg_split_walfile_name('000000020000000000000001')",
    );
    assert_eq!(split_timeline[0][0], "(1,2)");

    for bad in ["short", "00000001000000000000000Z", "0000000100000000000000000"] {
        let error = client
            .simple_query(&format!("SELECT pg_split_walfile_name('{bad}')"))
            .expect_err("invalid WAL file name fails");
        assert_eq!(error.sqlstate(), Some("22023"), "{bad}");
        assert!(
            error.to_string().contains(&format!("invalid WAL file name \"{bad}\"")),
            "{error}"
        );
    }
    assert_eq!(
        scalar(&mut client, "SELECT pg_split_walfile_name(NULL)"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_walfile_name_offset(NULL)"),
        None
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_options_to_table_and_pg_visible_in_snapshot() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let options = row_texts(
        &mut client,
        "SELECT * FROM pg_options_to_table(ARRAY['fillfactor=70', 'autovacuum_enabled=false', 'bare'])",
    );
    assert_eq!(options.len(), 3);
    assert_eq!(options[0][0], "(fillfactor,70)");
    assert_eq!(options[1][0], "(autovacuum_enabled,false)");
    assert_eq!(options[2][0], "(bare,)");

    let options_eq = row_texts(
        &mut client,
        "SELECT * FROM pg_options_to_table(ARRAY['a=b=c'])",
    );
    assert_eq!(options_eq[0][0], "(a,b=c)");
    assert_eq!(scalar(&mut client, "SELECT pg_options_to_table(NULL)"), None);

    for (sql, expected) in [
        ("SELECT pg_visible_in_snapshot(50::xid8, '100:200:')", Some("t")),
        ("SELECT pg_visible_in_snapshot(100::xid8, '100:200:')", Some("t")),
        ("SELECT pg_visible_in_snapshot(150::xid8, '100:200:')", Some("t")),
        ("SELECT pg_visible_in_snapshot(200::xid8, '100:200:')", Some("f")),
        ("SELECT pg_visible_in_snapshot(250::xid8, '100:200:')", Some("f")),
        (
            "SELECT pg_visible_in_snapshot(150::xid8, '100:200:120,150')",
            Some("f"),
        ),
        ("SELECT pg_visible_in_snapshot(150, '100:200:')", Some("t")),
        ("SELECT pg_visible_in_snapshot(NULL, '100:200:')", None),
        ("SELECT pg_visible_in_snapshot(150::xid8, NULL)", None),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), expected, "{sql}");
    }

    for bad in ["not-a-snapshot", "200:100:"] {
        let error = client
            .simple_query(&format!(
                "SELECT pg_visible_in_snapshot(150::xid8, '{bad}')"
            ))
            .expect_err("invalid snapshot fails");
        assert_eq!(error.sqlstate(), Some("22P02"), "{bad}");
        let error = client
            .simple_query(&format!(
                "SELECT * FROM pg_visible_in_snapshot(150::xid8, '{bad}')"
            ))
            .expect_err("invalid snapshot fails as FROM function");
        assert_eq!(error.sqlstate(), Some("22P02"), "{bad} from");
    }
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_visible_in_snapshot(50::xid8, '100:200:') FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn settings_prepared_statements_and_cursors_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements").as_deref(),
        Some("0")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_prepared_statement()::text").as_deref(),
        Some("{}")
    );

    run(&mut client, "PREPARE intro_stmt (int) AS SELECT $1 + 1");
    let prepared = row_texts(
        &mut client,
        "SELECT name, statement, from_sql, parameter_types, generic_plans, custom_plans FROM pg_prepared_statements",
    );
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0][0], "intro_stmt");
    assert!(prepared[0][1].contains("PREPARE"), "{:?}", prepared[0]);
    assert_eq!(prepared[0][2], "t");
    assert!(prepared[0][3].contains("int"), "{:?}", prepared[0]);
    assert_eq!(prepared[0][4], "0");
    assert_eq!(prepared[0][5], "0");
    let prepared_time = scalar(
        &mut client,
        "SELECT prepare_time FROM pg_prepared_statements WHERE name = 'intro_stmt'",
    );
    assert!(prepared_time.is_some(), "prepare_time is present");

    let function_rows = row_texts(&mut client, "SELECT * FROM pg_prepared_statement()");
    assert_eq!(function_rows.len(), 1);
    assert!(function_rows[0][0].contains("intro_stmt"));

    run(&mut client, "DEALLOCATE intro_stmt");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements").as_deref(),
        Some("0")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_prepared_statement()::text").as_deref(),
        Some("{}")
    );

    run(&mut client, "PREPARE second_stmt AS SELECT 2");
    run(&mut client, "DEALLOCATE ALL");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements").as_deref(),
        Some("0")
    );

    // pg_show_all_settings reflects session changes.
    let default_work_mem = scalar(
        &mut client,
        "SELECT setting FROM pg_settings WHERE name = 'work_mem'",
    )
    .expect("work_mem default");
    assert_eq!(default_work_mem, "4096");
    run(&mut client, "SET work_mem = '12MB'");
    let settings_rows = column(&mut client, "SELECT * FROM pg_show_all_settings()");
    assert!(settings_rows.len() > 10);
    assert!(
        contains_any(&settings_rows, "work_mem,12288"),
        "settings row for work_mem present"
    );
    assert!(contains_any(&settings_rows, "server_version"));
    let view_setting = scalar(
        &mut client,
        "SELECT setting FROM pg_settings WHERE name = 'work_mem'",
    );
    assert_eq!(view_setting.as_deref(), Some("12288"));
    let source = scalar(
        &mut client,
        "SELECT source FROM pg_settings WHERE name = 'work_mem'",
    );
    assert_eq!(source.as_deref(), Some("session"));

    run(&mut client, "SET application_name = 'introspection'");
    run(&mut client, "SELECT 1");
    let settings_rows = column(&mut client, "SELECT * FROM pg_show_all_settings()");
    assert!(contains_any(&settings_rows, "application_name,introspection"));

    // pg_cursors reflects DECLARE / CLOSE.
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_cursors").as_deref(),
        Some("0")
    );
    run(
        &mut client,
        "DECLARE scroll_cur SCROLL CURSOR FOR SELECT 1",
    );
    let cursors = row_texts(
        &mut client,
        "SELECT name, statement, is_holdable, is_binary, is_scrollable FROM pg_cursors",
    );
    assert_eq!(cursors.len(), 1);
    assert_eq!(cursors[0][0], "scroll_cur");
    assert!(cursors[0][1].to_uppercase().contains("SELECT"), "{:?}", cursors[0]);
    assert_eq!(cursors[0][2], "f");
    assert_eq!(cursors[0][3], "f");
    assert_eq!(cursors[0][4], "t");
    assert!(scalar(&mut client, "SELECT creation_time FROM pg_cursors").is_some());

    run(
        &mut client,
        "DECLARE held_cur BINARY WITH HOLD CURSOR FOR SELECT 2",
    );
    let held = row_texts(
        &mut client,
        "SELECT is_holdable, is_binary, is_scrollable FROM pg_cursors WHERE name = 'held_cur'",
    );
    assert_eq!(held.len(), 1);
    assert_eq!(held[0][0], "t");
    assert_eq!(held[0][1], "t");
    assert_eq!(held[0][2], "f");

    run(&mut client, "CLOSE scroll_cur");
    run(&mut client, "CLOSE held_cur");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_cursors").as_deref(),
        Some("0")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn timezone_functions_and_views_list_zoneinfo() {
    let zoneinfo_present = Path::new("/usr/share/zoneinfo").is_dir();
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let names = column(&mut client, "SELECT * FROM pg_timezone_names()");
    assert!(
        contains_any(&names, "UTC"),
        "UTC in timezone names"
    );
    if zoneinfo_present {
        assert!(names.len() > 100, "read tzdata zones: {}", names.len());
        assert!(contains_any(&names, "Europe/London"));
        assert!(contains_any(&names, "America/New_York"));
    }

    let view_names = row_texts(
        &mut client,
        "SELECT name, abbrev, utc_offset, is_dst FROM pg_timezone_names WHERE name = 'UTC'",
    );
    assert_eq!(view_names.len(), 1);
    assert_eq!(view_names[0][0], "UTC");
    assert_eq!(view_names[0][1], "UTC");
    assert_eq!(view_names[0][2], "00:00:00");
    assert_eq!(view_names[0][3], "f");

    let ny = row_texts(
        &mut client,
        "SELECT name, abbrev, utc_offset FROM pg_timezone_names WHERE name = 'America/New_York'",
    );
    if zoneinfo_present {
        assert_eq!(ny.len(), 1);
        assert!(!ny[0][1].is_empty());
        assert!(!ny[0][2].is_empty());
        assert_ne!(ny[0][2], "00:00:00");
    }

    let abbrevs = column(&mut client, "SELECT * FROM pg_timezone_abbrevs()");
    assert!(contains_any(&abbrevs, "UTC"));
    assert!(contains_any(&abbrevs, "EST"));
    assert!(contains_any(&abbrevs, "EDT"));

    let abbrev_view = row_texts(
        &mut client,
        "SELECT abbrev, utc_offset, is_dst FROM pg_timezone_abbrevs WHERE abbrev = 'UTC'",
    );
    assert_eq!(abbrev_view.len(), 1);
    assert_eq!(abbrev_view[0][0], "UTC");
    assert_eq!(abbrev_view[0][1], "00:00:00");
    assert_eq!(abbrev_view[0][2], "f");

    let abbrev_count: i64 = scalar(&mut client, "SELECT count(*) FROM pg_timezone_abbrevs")
        .expect("count")
        .parse()
        .expect("integer");
    assert!(abbrev_count > 10, "abbrev count {abbrev_count}");

    let abbrevs_func = column(&mut client, "SELECT * FROM pg_timezone_abbrevs_abbrevs()");
    assert!(contains_any(&abbrevs_func, "UTC"));
    let zone_func = column(&mut client, "SELECT * FROM pg_timezone_abbrevs_zone()");
    assert!(contains_any(&zone_func, "UTC"));

    run(&mut client, "SET timezone = 'America/New_York'");
    let zone_abbrevs = column(&mut client, "SELECT * FROM pg_timezone_abbrevs_zone()");
    assert!(contains_any(&zone_abbrevs, "EST"), "{zone_abbrevs:?}");
    let est = row_texts(
        &mut client,
        "SELECT abbrev, utc_offset, is_dst FROM pg_timezone_abbrevs WHERE abbrev = 'EST'",
    );
    assert!(!est.is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn aclexplode_and_pg_get_acl() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let exploded = row_texts(
        &mut client,
        "SELECT * FROM aclexplode(ARRAY['postgres=arwdDxt/postgres'])",
    );
    assert_eq!(exploded.len(), 7, "rows: {exploded:?}");
    assert!(contains_any(&exploded_flat(&exploded), "(10,10,SELECT,f)"));
    assert!(contains_any(&exploded_flat(&exploded), "(10,10,INSERT,f)"));
    assert!(contains_any(&exploded_flat(&exploded), "(10,10,TRUNCATE,f)"));

    let public = row_texts(
        &mut client,
        "SELECT * FROM aclexplode(ARRAY['=r*/10'])",
    );
    assert_eq!(public.len(), 1);
    assert_eq!(public[0][0], "(10,0,SELECT,t)");

    let multiple = row_texts(
        &mut client,
        "SELECT * FROM aclexplode(ARRAY['10=a/10', '20=r*/10'])",
    );
    assert_eq!(multiple.len(), 2);
    assert_eq!(multiple[0][0], "(10,10,INSERT,f)");
    assert_eq!(multiple[1][0], "(10,20,SELECT,t)");

    let error = client
        .simple_query("SELECT * FROM aclexplode(ARRAY['not-an-acl'])")
        .expect_err("malformed aclitem fails");
    assert_eq!(error.sqlstate(), Some("22P02"));
    assert!(error.to_string().contains("invalid input syntax for type aclitem"));
    assert_eq!(scalar(&mut client, "SELECT aclexplode(NULL)"), None);

    run(&mut client, "CREATE TABLE acl_table (id int, note text)");
    run(&mut client, "CREATE ROLE acl_grantee");
    let table_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_class WHERE relname = 'acl_table'",
    )
    .expect("table oid");
    run(&mut client, "GRANT SELECT ON acl_table TO acl_grantee");

    let acl = scalar(
        &mut client,
        &format!("SELECT pg_get_acl(1259, {table_oid}, 0)::text"),
    )
    .expect("pg_get_acl returns ACL array");
    assert!(acl.contains("=r/10"), "acl: {acl}");
    let grantee_oid = scalar(&mut client, "SELECT oid FROM pg_roles WHERE rolname = 'acl_grantee'")
        .expect("grantee oid");
    assert!(acl.contains(&format!("{grantee_oid}=r/10")), "acl: {acl}");

    assert_eq!(
        scalar(&mut client, "SELECT pg_get_acl(0, 0, 0)"),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_get_acl(1259, {table_oid}, 1)")
        ),
        None
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

fn exploded_flat(rows: &[Vec<String>]) -> Vec<String> {
    rows.iter().map(|row| row.join("|")).collect()
}

#[test]
fn auth_file_views_reflect_configuration_files() {
    let cluster = Cluster::new();
    let ident_path = cluster.path().join("pg_ident.conf");
    let mut ident = std::fs::read_to_string(&ident_path).expect("read pg_ident.conf");
    ident.push_str("\nmap1  system_user  db_user\n");
    std::fs::write(&ident_path, ident).expect("write pg_ident.conf");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rules = row_texts(
        &mut client,
        "SELECT rule_number, type, \"database\", user_name, address, netmask, auth_method, error FROM pg_hba_file_rules ORDER BY rule_number",
    );
    assert_eq!(rules.len(), 3, "rules: {rules:?}");
    assert_eq!(rules[0][0], "1");
    assert_eq!(rules[0][1], "local");
    assert_eq!(rules[0][2], "{all}");
    assert_eq!(rules[0][3], "{all}");
    assert_eq!(rules[0][6], "trust");
    assert_eq!(rules[1][1], "host");
    assert_eq!(rules[1][4], "127.0.0.1");
    assert_eq!(rules[1][5], "255.255.255.255");
    assert_eq!(rules[2][1], "host");
    assert_eq!(rules[2][4], "::1");
    assert_eq!(rules[2][5], "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff");
    assert!(rules.iter().all(|row| row[7].is_empty()));

    let mappings = row_texts(
        &mut client,
        "SELECT map_number, map_name, sys_name, pg_username, error FROM pg_ident_file_mappings ORDER BY map_number",
    );
    assert_eq!(mappings.len(), 1, "mappings: {mappings:?}");
    assert_eq!(mappings[0][0], "1");
    assert_eq!(mappings[0][1], "map1");
    assert_eq!(mappings[0][2], "system_user");
    assert_eq!(mappings[0][3], "db_user");
    assert!(mappings[0][4].is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn new_views_are_read_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for view in [
        "pg_config",
        "pg_prepared_statements",
        "pg_timezone_names",
        "pg_timezone_abbrevs",
        "pg_cursors",
        "pg_hba_file_rules",
        "pg_ident_file_mappings",
    ] {
        let error = client
            .simple_query(&format!("DROP TABLE {view}"))
            .expect_err("view cannot be dropped");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} drop");

        let error = client
            .simple_query(&format!("DELETE FROM {view}"))
            .expect_err("view is not writable");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} delete");
    }
    let error = client
        .simple_query("INSERT INTO pg_config VALUES ('a', 'b')")
        .expect_err("config view is not writable");
    assert_eq!(error.sqlstate(), Some("42501"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn introspection_snapshots_stay_fresh_after_cache_warmup() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Populate every cached snapshot on statements that do not read them.
    for _ in 0..3 {
        assert_eq!(scalar(&mut client, "SELECT 1").as_deref(), Some("1"));
    }
    let _ = scalar(&mut client, "SELECT count(*) FROM pg_settings");
    let _ = scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements");
    let _ = scalar(&mut client, "SELECT count(*) FROM pg_cursors");

    // SET invalidates the cached GUC snapshots even after unrelated queries.
    run(&mut client, "SET work_mem = '16MB'");
    for _ in 0..2 {
        let _ = scalar(&mut client, "SELECT 1");
    }
    assert_eq!(
        scalar(
            &mut client,
            "SELECT setting FROM pg_settings WHERE name = 'work_mem'"
        )
        .as_deref(),
        Some("16384")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT source FROM pg_settings WHERE name = 'work_mem'"
        )
        .as_deref(),
        Some("session")
    );
    assert!(
        column(&mut client, "SELECT * FROM pg_show_all_settings()")
            .iter()
            .any(|row| row.contains("work_mem,16384"))
    );

    // RESET invalidates the cache as well.
    run(&mut client, "RESET work_mem");
    let _ = scalar(&mut client, "SELECT 1");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT setting FROM pg_settings WHERE name = 'work_mem'"
        )
        .as_deref(),
        Some("4096")
    );

    // Restoring SET LOCAL at COMMIT invalidates the cache.
    run(&mut client, "BEGIN");
    run(&mut client, "SET LOCAL work_mem = '32MB'");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT setting FROM pg_settings WHERE name = 'work_mem'"
        )
        .as_deref(),
        Some("32768")
    );
    run(&mut client, "COMMIT");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT setting FROM pg_settings WHERE name = 'work_mem'"
        )
        .as_deref(),
        Some("4096")
    );

    // The prepared-statement snapshot tracks PREPARE/DEALLOCATE after warmup.
    run(&mut client, "PREPARE cache_stmt (int) AS SELECT $1");
    let _ = scalar(&mut client, "SELECT 1");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements").as_deref(),
        Some("1")
    );
    assert_eq!(
        row_texts(&mut client, "SELECT * FROM pg_prepared_statement()").len(),
        1
    );
    run(&mut client, "DEALLOCATE cache_stmt");
    let _ = scalar(&mut client, "SELECT 1");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_prepared_statements").as_deref(),
        Some("0")
    );

    // The cursor snapshot tracks DECLARE/CLOSE after warmup.
    run(&mut client, "DECLARE cache_cur CURSOR FOR SELECT 1");
    let _ = scalar(&mut client, "SELECT 1");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_cursors").as_deref(),
        Some("1")
    );
    run(&mut client, "CLOSE cache_cur");
    let _ = scalar(&mut client, "SELECT 1");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_cursors").as_deref(),
        Some("0")
    );

    // User views over the introspection views must still see full metadata
    // and current rows through the cached session context.
    run(&mut client, "SET work_mem = '8MB'");
    run(
        &mut client,
        "CREATE VIEW cached_settings_view AS \
         SELECT name, context, vartype FROM pg_settings",
    );
    let settings_view = row_texts(
        &mut client,
        "SELECT context, vartype FROM cached_settings_view WHERE name = 'work_mem'",
    );
    assert_eq!(settings_view.len(), 1);
    assert_eq!(settings_view[0][0], "user");
    assert_eq!(settings_view[0][1], "integer");

    run(&mut client, "PREPARE wrap_stmt AS SELECT 1");
    run(
        &mut client,
        "CREATE VIEW cached_prepared_view AS \
         SELECT count(*) AS n FROM pg_prepared_statements",
    );
    assert_eq!(
        scalar(&mut client, "SELECT n FROM cached_prepared_view").as_deref(),
        Some("1")
    );
    run(&mut client, "DEALLOCATE wrap_stmt");

    run(&mut client, "DECLARE wrap_cur CURSOR FOR SELECT 1");
    run(
        &mut client,
        "CREATE VIEW cached_cursors_view AS \
         SELECT count(*) AS n FROM pg_cursors",
    );
    assert_eq!(
        scalar(&mut client, "SELECT n FROM cached_cursors_view").as_deref(),
        Some("1")
    );
    run(&mut client, "CLOSE wrap_cur");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
