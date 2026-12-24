//! Session behaviour against an in-process mock server built on
//! `rusty_pgwire`.
//!
//! Each test starts a one-connection TCP server, connects a real
//! [`rusty_client::Client`] to it through [`connect_client`], and drives a
//! [`Session`] with a script. The server records every SQL string it receives
//! and any `COPY FROM STDIN` payload, which lets the tests assert what the
//! terminal sent without a real database.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rusty_client::{ClientOptions, SslMode};
use rusty_pgwire::{
    CopyFormat, ErrorFields, FieldDescription, FrontendMessage, StartupRequest, StatementTarget,
    TransactionStatus, authentication_ok, backend_key_data, close_complete, command_complete,
    copy_in_response, copy_out_response, data_row, error_response, no_data, parameter_description,
    parameter_status, parse_complete, read_frontend_message, read_startup, ready_for_query,
    row_description,
};
use rusty_psql::format::PrintSettings;
use rusty_psql::session::{Session, SessionConfig, connect_client};
use rusty_psql::terminal::TestTerminal;

#[derive(Default)]
struct MockState {
    queries: Vec<String>,
    copy_in: Vec<u8>,
    parsed: Option<String>,
}

struct MockServer {
    port: u16,
    state: Arc<Mutex<MockState>>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("local address").port();
        let state = Arc::new(Mutex::new(MockState::default()));
        let thread_state = Arc::clone(&state);
        let handle = std::thread::spawn(move || serve(listener, thread_state));
        Self {
            port,
            state,
            handle: Some(handle),
        }
    }

    fn options(&self) -> ClientOptions {
        ClientOptions::new("tester")
            .with_host("127.0.0.1")
            .with_port(self.port)
            .with_database("postgres")
            .with_sslmode(SslMode::Prefer)
    }

    fn join(mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(listener: TcpListener, state: Arc<Mutex<MockState>>) {
    let Ok((mut stream, _)) = listener.accept() else {
        return;
    };
    loop {
        match read_startup(&mut stream) {
            Ok(StartupRequest::Ssl) | Ok(StartupRequest::GssEnc) => {
                if stream.write_all(b"N").is_err() {
                    return;
                }
            }
            Ok(StartupRequest::Startup { .. }) => break,
            Ok(StartupRequest::Cancel { .. }) | Err(_) => return,
        }
    }

    let mut hello = Vec::new();
    hello.extend(authentication_ok());
    hello.extend(parameter_status("server_version", "16.0"));
    hello.extend(parameter_status("is_superuser", "on"));
    hello.extend(parameter_status("client_encoding", "UTF8"));
    hello.extend(backend_key_data(1, 2));
    hello.extend(ready_for_query(TransactionStatus::Idle));
    if stream.write_all(&hello).is_err() {
        return;
    }

    loop {
        match read_frontend_message(&mut stream) {
            Ok(FrontendMessage::Query(sql)) => {
                state.lock().unwrap().queries.push(sql.clone());
                if !respond(&mut stream, &sql, &state) {
                    return;
                }
            }
            Ok(FrontendMessage::Parse(message)) => {
                state.lock().unwrap().parsed = Some(message.query);
                if stream.write_all(&parse_complete()).is_err() {
                    return;
                }
            }
            Ok(FrontendMessage::Describe(message)) => {
                let target = message.target;
                let mut out = parameter_description(&[]);
                if target == StatementTarget::Statement {
                    let parsed = state.lock().unwrap().parsed.clone().unwrap_or_default();
                    if parsed.contains("AS answer") {
                        out.extend(row_description(&[field("answer", 23), field("label", 25)]));
                    } else {
                        out.extend(no_data());
                    }
                } else {
                    out.extend(no_data());
                }
                if stream.write_all(&out).is_err() {
                    return;
                }
            }
            Ok(FrontendMessage::Close(_)) => {
                if stream.write_all(&close_complete()).is_err() {
                    return;
                }
            }
            Ok(FrontendMessage::Sync) => {
                if stream
                    .write_all(&ready_for_query(TransactionStatus::Idle))
                    .is_err()
                {
                    return;
                }
            }
            Ok(FrontendMessage::Terminate) | Err(_) => return,
            Ok(FrontendMessage::CopyData(data)) => {
                state.lock().unwrap().copy_in.extend(data);
            }
            Ok(_) => {}
        }
    }
}

fn respond(stream: &mut std::net::TcpStream, sql: &str, state: &Arc<Mutex<MockState>>) -> bool {
    let upper = sql.trim_start().to_ascii_uppercase();
    let mut out = Vec::new();
    if upper.starts_with("COPY") && upper.contains("FROM STDIN") {
        out.extend(copy_in_response(CopyFormat::Text, &[0]));
        if stream.write_all(&out).is_err() {
            return false;
        }
        loop {
            match read_frontend_message(stream) {
                Ok(FrontendMessage::CopyData(data)) => {
                    state.lock().unwrap().copy_in.extend(data);
                }
                Ok(FrontendMessage::CopyDone) | Ok(FrontendMessage::CopyFail(_)) => break,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        let rows = state
            .lock()
            .unwrap()
            .copy_in
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
        let mut tail = command_complete(&format!("COPY {rows}"));
        tail.extend(ready_for_query(TransactionStatus::Idle));
        return stream.write_all(&tail).is_ok();
    }

    if upper.starts_with("COPY") && upper.contains("TO STDOUT") {
        out.extend(copy_out_response(CopyFormat::Text, &[0]));
        out.extend(frame(b'd', b"1\talice\n"));
        out.extend(frame(b'c', &[]));
        out.extend(command_complete("COPY 1"));
        out.extend(ready_for_query(TransactionStatus::Idle));
        return stream.write_all(&out).is_ok();
    }

    if sql.contains("boom") {
        let fields = ErrorFields::new("ERROR", "42P01", "relation \"boom\" does not exist")
            .with_detail("there is no such relation")
            .with_hint("create it first");
        out.extend(error_response(&fields));
    } else if sql.contains("positioned") {
        let fields =
            ErrorFields::new("ERROR", "42703", "column \"nope\" does not exist").with_position(8);
        out.extend(error_response(&fields));
    } else if sql.contains("AS answer") {
        out.extend(row_description(&[field("answer", 23), field("label", 25)]));
        out.extend(data_row(&[Some(b"42"), Some(b"x")]));
        out.extend(command_complete("SELECT 1"));
    } else if sql.contains("AS two") {
        out.extend(row_description(&[field("n", 23)]));
        out.extend(data_row(&[Some(b"1")]));
        out.extend(data_row(&[Some(b"2")]));
        out.extend(command_complete("SELECT 2"));
    } else if sql.contains("pg_get_functiondef") {
        out.extend(row_description(&[field("Definition", 25)]));
        out.extend(data_row(&[Some(
            b"CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;",
        )]));
        out.extend(command_complete("SELECT 1"));
    } else if sql.contains("SELECT c.oid, c.relkind::text AS \"Kind\"") {
        out.extend(row_description(&[
            field("oid", 26),
            field("Kind", 25),
            field("Schema", 19),
            field("Name", 19),
        ]));
        out.extend(data_row(&[
            Some(b"1"),
            Some(b"r"),
            Some(b"public"),
            Some(b"people"),
        ]));
        out.extend(command_complete("SELECT 1"));
    } else if sql.contains("SELECT relname FROM pg_catalog.pg_class") {
        out.extend(row_description(&[field("relname", 19)]));
        out.extend(data_row(&[Some(b"people")]));
        out.extend(data_row(&[Some(b"orders")]));
        out.extend(command_complete("SELECT 2"));
    } else if sql.contains("SELECT a.attname FROM pg_catalog.pg_attribute") {
        out.extend(row_description(&[field("attname", 19)]));
        out.extend(data_row(&[Some(b"id")]));
        out.extend(data_row(&[Some(b"name")]));
        out.extend(command_complete("SELECT 2"));
    } else if sql.contains("AS cmd") {
        out.extend(row_description(&[field("cmd", 25)]));
        out.extend(data_row(&[Some(b"SELECT 1 AS one;")]));
        out.extend(command_complete("SELECT 1"));
    } else if sql.contains("FROM pg_catalog.pg_class") && sql.contains("relkind") {
        out.extend(row_description(&[
            field("Schema", 19),
            field("Name", 19),
            field("Type", 25),
            field("Owner", 19),
        ]));
        out.extend(data_row(&[
            Some(b"public"),
            Some(b"foo"),
            Some(b"table"),
            Some(b"postgres"),
        ]));
        out.extend(data_row(&[
            Some(b"public"),
            Some(b"bar"),
            Some(b"table"),
            Some(b"postgres"),
        ]));
        out.extend(command_complete("SELECT 2"));
    } else if upper.starts_with("SELECT") {
        out.extend(row_description(&[FieldDescription::new("?column?")]));
        out.extend(data_row(&[Some(b"1")]));
        out.extend(command_complete("SELECT 1"));
    } else {
        out.extend(command_complete("OK"));
    }
    out.extend(ready_for_query(TransactionStatus::Idle));
    stream.write_all(&out).is_ok()
}

fn field(name: &str, type_oid: i32) -> FieldDescription {
    let mut description = FieldDescription::new(name);
    description.type_oid = type_oid;
    description
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&(payload.len() as i32 + 4).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

struct Run {
    out: String,
    err: String,
    had_error: bool,
    state: Arc<Mutex<MockState>>,
}

fn run_script(script: &str) -> Run {
    run_with_config(script, SessionConfig::default())
}

fn run_with_config(script: &str, config: SessionConfig) -> Run {
    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect to mock server");
    let mut session = Session::new(client, options, config);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut input = Cursor::new(script);
    let had_error = session
        .run_script(&mut input, &mut out, &mut err)
        .expect("run script");
    drop(session);
    let state = Arc::clone(&server.state);
    server.join();
    Run {
        out: String::from_utf8(out).expect("utf-8 output"),
        err: String::from_utf8(err).expect("utf-8 error output"),
        had_error,
        state,
    }
}

fn queries(run: &Run) -> Vec<String> {
    run.state.lock().unwrap().queries.clone()
}

fn run_binary(server: &MockServer, args: &[&str], input: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_psql"))
        .arg("-X")
        .arg("-h")
        .arg("127.0.0.1")
        .arg("-p")
        .arg(server.port.to_string())
        .arg("-U")
        .arg("tester")
        .arg("-d")
        .arg("postgres")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn psql");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).expect("write stdin");
    }
    child.wait_with_output().expect("wait for psql")
}

fn binary_stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn binary_stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("rusty_psql_mock_{}_{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn write_file(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write temp file");
}

#[test]
fn executes_and_prints_a_select() {
    let run = run_script("SELECT 42 AS answer;\n");
    assert!(!run.had_error);
    assert!(run.out.contains("answer"), "{}", run.out);
    assert!(run.out.contains("42"), "{}", run.out);
    assert!(run.out.contains("(1 row)"), "{}", run.out);
    assert_eq!(queries(&run), vec!["SELECT 42 AS answer;".to_owned()]);
}

#[test]
fn g_executes_the_pending_buffer() {
    let run = run_script("SELECT 42 AS answer\n\\g\n");
    assert!(!run.had_error);
    assert!(run.out.contains("42"), "{}", run.out);
    assert_eq!(queries(&run).len(), 1);
}

#[test]
fn gx_uses_expanded_output() {
    let run = run_script("SELECT 42 AS answer\n\\gx\n");
    assert!(!run.had_error);
    assert!(run.out.contains("-[ RECORD 1 ]"), "{}", run.out);
    assert!(run.out.contains("answer | 42"), "{}", run.out);
}

#[test]
fn gset_stores_columns_in_prefixed_variables() {
    let run =
        run_script("SELECT 42 AS answer, 'x' AS label\n\\gset p_\n\\echo :p_answer :p_label\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(run.out.contains("42 x"), "{}", run.out);
    assert!(!run.out.contains("RECORD"), "{}", run.out);
}

#[test]
fn gset_rejects_multiple_rows() {
    let run = run_script("SELECT 1 AS two\n\\gset\n");
    assert!(run.had_error);
    assert!(run.err.contains("expected exactly one"), "{}", run.err);
}

#[test]
fn watch_is_bounded_by_the_argument() {
    let run = run_script("SELECT 42 AS answer\n\\watch 0 2\n");
    assert!(!run.had_error);
    assert_eq!(
        queries(&run)
            .iter()
            .filter(|query| query.contains("SELECT 42 AS answer"))
            .count(),
        2
    );
}

#[test]
fn watch_is_bounded_by_the_session_limit() {
    let config = SessionConfig {
        watch_limit: Some(3),
        ..SessionConfig::default()
    };
    let run = run_with_config("SELECT 42 AS answer\n\\watch 0\n", config);
    assert!(!run.had_error);
    assert_eq!(
        queries(&run)
            .iter()
            .filter(|query| query.contains("SELECT 42 AS answer"))
            .count(),
        3
    );
}

#[test]
fn variable_forms_are_interpolated_before_sending() {
    let run = run_script("\\set who O'Brien\nSELECT :'who', :\"who\", :{?who}, :{?nope};\n");
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(
        queries(&run),
        vec!["SELECT 'O''Brien', \"O'Brien\", TRUE, FALSE;".to_owned()]
    );
}

#[test]
fn special_variables_track_success_and_failure() {
    let run = run_script(
        "SELECT 42 AS answer;\n\\echo :SQLSTATE :ERROR :ROW_COUNT\n\
         SELECT boom;\n\\echo :SQLSTATE :ERROR :LAST_ERROR_MESSAGE\n",
    );
    assert!(run.out.contains("00000 false 1"), "{}", run.out);
    assert!(
        run.out
            .contains("42P01 true relation \"boom\" does not exist"),
        "{}",
        run.out
    );
    assert!(run.err.contains("ERROR:  relation \"boom\" does not exist"));
}

#[test]
fn pset_changes_output_format_and_null() {
    let run = run_script("\\pset format unaligned\n\\pset null NULL\nSELECT 42 AS answer;\n");
    assert!(!run.had_error);
    assert!(run.out.contains("answer|label"), "{}", run.out);
    assert!(run.out.contains("42|x"), "{}", run.out);
}

#[test]
fn pset_without_arguments_prints_a_summary() {
    let run = run_script("\\pset\n");
    assert!(run.out.contains("Output format is aligned."), "{}", run.out);
    assert!(run.out.contains("Border style is 1."), "{}", run.out);
}

#[test]
fn output_redirection_sends_results_to_a_file() {
    let directory = temp_dir("redirect");
    let file = directory.join("out.txt");
    let script = format!(
        "\\o '{}'\nSELECT 42 AS answer;\n\\o\nSELECT 42 AS answer;\n",
        file.display()
    );
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    let redirected = fs::read_to_string(&file).expect("redirected output");
    assert_eq!(redirected.matches("(1 row)").count(), 1, "{redirected}");
    assert_eq!(run.out.matches("(1 row)").count(), 1, "{}", run.out);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn qecho_follows_redirection_but_echo_does_not() {
    let directory = temp_dir("qecho");
    let file = directory.join("out.txt");
    let script = format!(
        "\\o '{}'\n\\qecho hello\n\\echo world\n\\o -\n",
        file.display()
    );
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello\n");
    assert!(run.out.contains("world"), "{}", run.out);
    assert!(!run.out.contains("hello"), "{}", run.out);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn copy_from_reads_the_file_and_sends_its_bytes() {
    let directory = temp_dir("copy_from");
    let file = directory.join("data.csv");
    write_file(&file, "1,alice\n2,bob\n");
    let script = format!(
        "\\copy t (a, b) from '{}' with (format csv)\n",
        file.display()
    );
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(
        queries(&run),
        vec!["COPY t (a, b) FROM STDIN WITH (FORMAT csv)".to_owned()]
    );
    assert_eq!(
        run.state.lock().unwrap().copy_in,
        b"1,alice\n2,bob\n".to_vec()
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn copy_to_writes_the_server_data_to_a_file() {
    let directory = temp_dir("copy_to");
    let file = directory.join("out.tsv");
    let script = format!("\\copy t to '{}'\n", file.display());
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(fs::read_to_string(&file).unwrap(), "1\talice\n");
    assert_eq!(queries(&run), vec!["COPY t TO STDOUT".to_owned()]);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn ir_resolves_relative_to_the_running_script() {
    let directory = temp_dir("ir");
    let sub = directory.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let main = directory.join("main.sql");
    write_file(&main, "\\ir sub/child.sql\n");
    write_file(&sub.join("child.sql"), "\\ir grand.sql\n");
    write_file(&sub.join("grand.sql"), "\\echo grand-ok\n");

    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let mut session = Session::new(client, options, SessionConfig::default());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let had_error = session
        .run_file(&main, &mut out, &mut err)
        .expect("run main script");
    drop(session);
    server.join();
    assert!(!had_error, "{}", String::from_utf8_lossy(&err));
    assert!(
        String::from_utf8(out).unwrap().contains("grand-ok"),
        "relative include did not run"
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn catalog_meta_command_sends_catalog_sql() {
    let run = run_script("\\dt\n");
    assert!(!run.had_error, "{}", run.err);
    let queries = queries(&run);
    assert_eq!(queries.len(), 1);
    assert!(
        queries[0].starts_with("SELECT n.nspname AS \"Schema\""),
        "{}",
        queries[0]
    );
    assert!(queries[0].contains("c.relkind::text IN ('r', 'p', 'f')"));
}

#[test]
fn encoding_sends_a_set_statement() {
    let run = run_script("\\encoding UTF8\n");
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(
        queries(&run),
        vec!["SET client_encoding TO 'UTF8'".to_owned()]
    );
}

#[test]
fn encoding_without_argument_shows_the_current_encoding() {
    let run = run_script("\\encoding\n");
    assert!(run.out.contains("UTF8"), "{}", run.out);
}

#[test]
fn pset_key_without_value_reports_it() {
    let run = run_script("\\pset format\n");
    assert!(run.out.contains("Output format is aligned."), "{}", run.out);
}

#[test]
fn stubs_print_clear_messages() {
    let run = run_script("\\password\n\\lo_list\n\\h SELECT\n\\h nope\n");
    assert!(run.had_error);
    assert!(
        run.err.contains("cannot prompt without a terminal"),
        "{}",
        run.err
    );
    assert!(run.err.contains("Large object support"), "{}", run.err);
    assert!(run.out.contains("Command:     SELECT"), "{}", run.out);
    assert!(
        run.out.contains("No help available for \"nope\"."),
        "{}",
        run.out
    );
}

#[test]
fn unknown_meta_command_is_an_error() {
    let run = run_script("\\nope\n");
    assert!(run.had_error);
    assert!(run.err.contains("invalid command \\nope"), "{}", run.err);
}

#[test]
fn set_unset_and_reset_manage_variables() {
    let run = run_script("\\set a 1\n\\set b 2\n\\unset a\n\\echo :a :b\n\\reset\n\\echo :b\n");
    assert!(run.out.contains(":a 2"), "{}", run.out);
    assert!(run.out.trim_end().ends_with(":b"), "{}", run.out);
}

#[test]
fn pset_border_and_title_affect_aligned_output() {
    let run = run_script("\\pset border 2\n\\pset title T\nSELECT 42 AS answer;\n");
    assert!(!run.had_error);
    assert!(run.out.contains("+--------+-------+"), "{}", run.out);
    assert!(run.out.contains('T'), "{}", run.out);
}

#[test]
fn variables_from_the_command_line_are_available() {
    let mut variables = BTreeMap::new();
    variables.insert("greeting".to_owned(), "hi".to_owned());
    let config = SessionConfig {
        variables,
        ..SessionConfig::default()
    };
    let run = run_with_config("\\echo :greeting\n", config);
    assert!(run.out.contains("hi"), "{}", run.out);
}

#[test]
fn print_settings_from_configuration_are_used() {
    let config = SessionConfig {
        settings: PrintSettings {
            format: rusty_psql::format::OutputFormat::Unaligned,
            ..PrintSettings::default()
        },
        ..SessionConfig::default()
    };
    let run = run_with_config("SELECT 42 AS answer;\n", config);
    assert!(run.out.contains("answer|label"), "{}", run.out);
}

#[test]
fn gexec_executes_every_result_cell() {
    let run = run_script("SELECT 'SELECT 1 AS one;' AS cmd\n\\gexec\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(
        queries(&run)
            .iter()
            .any(|query| query == "SELECT 1 AS one;"),
        "{:?}",
        queries(&run)
    );
}

#[test]
fn gdesc_describes_without_executing() {
    let run = run_script("SELECT 42 AS answer\n\\gdesc\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(queries(&run).is_empty(), "{:?}", queries(&run));
    assert!(run.out.contains("answer"), "{}", run.out);
    assert!(run.out.contains("integer"), "{}", run.out);
}

#[test]
fn gset_prefix_uses_an_underscore_suffix() {
    let run =
        run_script("SELECT 42 AS answer, 'x' AS label\n\\gset p\n\\echo :p_answer :p_label\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(run.out.contains("42 x"), "{}", run.out);
    assert!(!run.out.contains(":p_answer"), "{}", run.out);
}

#[test]
fn g_target_writes_query_output_to_a_file() {
    let directory = temp_dir("g_target");
    let file = directory.join("result.txt");
    let script = format!("SELECT 42 AS answer\n\\g '{}'\n", file.display());
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    let written = fs::read_to_string(&file).expect("target output");
    assert!(written.contains("42"), "{written}");
    assert!(!run.out.contains("(1 row)"), "{}", run.out);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn gx_target_writes_expanded_output() {
    let directory = temp_dir("gx_target");
    let file = directory.join("result.txt");
    let script = format!("SELECT 42 AS answer\n\\gx '{}'\n", file.display());
    let run = run_script(&script);
    assert!(!run.had_error, "{}", run.err);
    let written = fs::read_to_string(&file).expect("target output");
    assert!(written.contains("-[ RECORD 1 ]"), "{written}");
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn copy_from_stdin_stops_at_the_terminator() {
    let run = run_script("\\copy t from stdin\n1\tone\n2\ttwo\n\\.\n\\echo after\n");
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(
        run.state.lock().unwrap().copy_in,
        b"1\tone\n2\ttwo\n".to_vec()
    );
    assert!(run.out.contains("after"), "{}", run.out);
}

#[test]
fn conditionals_skip_inactive_branches() {
    let script = r"\if true
SELECT 1 AS yes;
\elif true
SELECT 2 AS elif_branch;
\else
SELECT 3 AS no;
\endif
\if false
SELECT 4 AS skipped;
\else
SELECT 5 AS else_branch;
\endif
";
    let run = run_script(script);
    assert!(!run.had_error, "{}", run.err);
    let queries = queries(&run);
    assert!(
        queries.iter().any(|query| query.contains("AS yes")),
        "{queries:?}"
    );
    assert!(
        queries.iter().any(|query| query.contains("AS else_branch")),
        "{queries:?}"
    );
    assert!(
        !queries.iter().any(|query| query.contains("AS elif_branch")),
        "{queries:?}"
    );
    assert!(
        !queries.iter().any(|query| query.contains("AS no")),
        "{queries:?}"
    );
    assert!(
        !queries.iter().any(|query| query.contains("AS skipped")),
        "{queries:?}"
    );
}

#[test]
fn unbalanced_conditional_is_an_error_at_eof() {
    let run = run_script("\\if true\n\\if false\nSELECT 1 AS skipped;\n\\endif\n");
    assert!(run.had_error);
    assert!(run.err.contains("unterminated"), "{}", run.err);
    assert!(
        !queries(&run)
            .iter()
            .any(|query| query.contains("AS skipped")),
        "{:?}",
        queries(&run)
    );
}

#[test]
fn catalog_pattern_filter_supports_wildcards() {
    let run = run_script("\\dt *ar\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(run.out.contains("bar"), "{}", run.out);
    assert!(!run.out.contains("foo"), "{}", run.out);
}

#[test]
fn editor_mode_executes_multiline_input() {
    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let mut session = Session::new(client, options, SessionConfig::default());
    let mut terminal = TestTerminal::new(b"SELECT 1,\r2;\r\\q\r");
    let mut out = Vec::new();
    let mut err = Vec::new();
    session
        .run_interactive_editor(&mut terminal, &mut out, &mut err)
        .expect("editor session");
    drop(session);
    let state = Arc::clone(&server.state);
    server.join();
    let out = String::from_utf8(out).expect("utf-8");
    assert!(out.contains("(1 row)"), "{out}");
    let queries = state.lock().unwrap().queries.clone();
    assert!(
        queries.iter().any(|query| query.contains("SELECT 1,\n2;")),
        "{queries:?}"
    );
}

#[test]
fn editor_ctrl_c_discards_the_pending_statement() {
    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let mut session = Session::new(client, options, SessionConfig::default());
    let mut terminal = TestTerminal::new(b"SELECT 1\r\x03SELECT 2;\r\\q\r");
    let mut out = Vec::new();
    let mut err = Vec::new();
    session
        .run_interactive_editor(&mut terminal, &mut out, &mut err)
        .expect("editor session");
    drop(session);
    let state = Arc::clone(&server.state);
    server.join();
    let queries = state.lock().unwrap().queries.clone();
    assert!(
        !queries.iter().any(|query| query.contains("SELECT 1")),
        "{queries:?}"
    );
    assert!(
        queries.iter().any(|query| query.contains("SELECT 2")),
        "{queries:?}"
    );
}

fn run_editor(terminal_bytes: &[u8]) -> (String, String, Vec<String>) {
    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let mut session = Session::new(client, options, SessionConfig::default());
    let mut terminal = TestTerminal::new(terminal_bytes);
    let mut out = Vec::new();
    let mut err = Vec::new();
    session
        .run_interactive_editor(&mut terminal, &mut out, &mut err)
        .expect("editor session");
    drop(session);
    let state = Arc::clone(&server.state);
    server.join();
    let queries = state.lock().unwrap().queries.clone();
    (
        String::from_utf8(out).expect("utf-8"),
        String::from_utf8(err).expect("utf-8"),
        queries,
    )
}

#[test]
fn tab_completes_relation_names_from_the_catalog() {
    let (_, err, queries) = run_editor(b"SELECT * FROM pe\t;\r\\q\r");
    assert!(err.is_empty(), "{err}");
    assert!(
        queries.iter().any(|query| query.contains("FROM people;")),
        "{queries:?}"
    );
}

#[test]
fn tab_completes_column_names_for_a_relation_in_the_statement() {
    let (_, err, queries) = run_editor(b"SELECT * FROM people WHERE na\t;\r\\q\r");
    assert!(err.is_empty(), "{err}");
    assert!(
        queries.iter().any(|query| query.contains("WHERE name;")),
        "{queries:?}"
    );
}

#[test]
fn editor_history_is_loaded_and_saved_with_a_maximum() {
    let directory = temp_dir("editor_history");
    let path = directory.join("history");
    fs::write(&path, "old line\n").expect("seed history");
    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let config = SessionConfig {
        history_path: Some(path.clone()),
        history_max: 2,
        ..SessionConfig::default()
    };
    let mut session = Session::new(client, options, config);
    let mut terminal = TestTerminal::new(b"SELECT 1;\r\x04");
    let mut out = Vec::new();
    let mut err = Vec::new();
    session
        .run_interactive_editor(&mut terminal, &mut out, &mut err)
        .expect("editor session");
    drop(session);
    server.join();
    assert_eq!(
        fs::read_to_string(&path).expect("saved history"),
        "old line\nSELECT 1;\n"
    );
    let _ = fs::remove_dir_all(directory);
}

#[cfg(unix)]
#[test]
fn ef_editor_roundtrip_executes_the_edited_definition() {
    use std::os::unix::fs::PermissionsExt;

    let directory = temp_dir("ef_roundtrip");
    let editor = directory.join("editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf '%s\\n' 'CREATE OR REPLACE FUNCTION f() RETURNS int AS $$ SELECT 2; $$ LANGUAGE sql;' > \"$1\"\n",
    )
    .expect("write editor");
    let mut permissions = fs::metadata(&editor)
        .expect("editor metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&editor, permissions).expect("make editor executable");

    let server = MockServer::start();
    let options = server.options();
    let (client, options) = connect_client(options, false).expect("connect");
    let config = SessionConfig {
        editor: Some(editor.to_string_lossy().into_owned()),
        ..SessionConfig::default()
    };
    let mut session = Session::new(client, options, config);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut input = Cursor::new("\\ef f\n");
    session
        .run_script(&mut input, &mut out, &mut err)
        .expect("run script");
    drop(session);
    let state = Arc::clone(&server.state);
    server.join();
    let queries = state.lock().unwrap().queries.clone();
    assert!(
        queries
            .iter()
            .any(|query| query.starts_with("CREATE OR REPLACE FUNCTION f()")),
        "{queries:?}"
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn expanded_describe_output() {
    let run = run_script("\\x\n\\d people\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(run.out.contains("-[ RECORD 1 ]"), "{}", run.out);
    assert!(run.out.contains("Table \"public.people\""), "{}", run.out);
}

#[test]
fn binary_copy_moves_raw_bytes() {
    let directory = temp_dir("binary_copy");
    let file = directory.join("data.bin");
    fs::write(&file, [0u8, 1, 2, 255]).expect("write binary data");
    let run = run_script(&format!(
        "\\copy t from '{}' with (format binary)\n",
        file.display()
    ));
    assert!(!run.had_error, "{}", run.err);
    assert_eq!(
        queries(&run),
        vec!["COPY t FROM STDIN WITH (FORMAT binary)"]
    );
    assert_eq!(run.state.lock().unwrap().copy_in, vec![0, 1, 2, 255]);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn on_error_stop_exits_with_three() {
    let server = MockServer::start();
    let output = run_binary(&server, &["--set", "ON_ERROR_STOP=on"], "SELECT boom;\n");
    let state = Arc::clone(&server.state);
    server.join();
    assert_eq!(output.status.code(), Some(3), "{}", binary_stderr(&output));
    assert_eq!(
        state.lock().unwrap().queries,
        vec!["SELECT boom;".to_owned()]
    );
}

#[test]
fn single_transaction_wraps_and_rolls_back() {
    let server = MockServer::start();
    let output = run_binary(&server, &["--single-transaction"], "SELECT boom;\n");
    let state = Arc::clone(&server.state);
    server.join();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        state.lock().unwrap().queries,
        vec![
            "BEGIN".to_owned(),
            "SELECT boom;".to_owned(),
            "ROLLBACK".to_owned()
        ]
    );
}

#[test]
fn echo_all_and_echo_queries_differ() {
    let server = MockServer::start();
    let all = run_binary(&server, &["-a"], "\\echo hi\nSELECT 1;\n");
    server.join();
    let text = binary_stdout(&all);
    assert!(text.contains("\\echo hi"), "{text}");
    assert!(text.contains("SELECT 1;"), "{text}");

    let server = MockServer::start();
    let queries_only = run_binary(&server, &["-e"], "\\echo hi\nSELECT 1;\n");
    server.join();
    let text = binary_stdout(&queries_only);
    assert!(!text.contains("\\echo hi"), "{text}");
    assert!(text.contains("SELECT 1;"), "{text}");
}

#[test]
fn file_dash_reads_stdin() {
    let server = MockServer::start();
    let output = run_binary(&server, &["-f", "-"], "SELECT 1;\n");
    let state = Arc::clone(&server.state);
    server.join();
    assert!(output.status.success(), "{}", binary_stderr(&output));
    assert_eq!(state.lock().unwrap().queries, vec!["SELECT 1;".to_owned()]);
}

#[test]
fn zero_separators_are_used_in_unaligned_output() {
    let server = MockServer::start();
    let output = run_binary(&server, &["-A", "-z", "-0"], "SELECT 1;\n");
    server.join();
    assert!(output.status.success(), "{}", binary_stderr(&output));
    assert!(
        output.stdout.starts_with(b"?column?\x001\x00"),
        "{:?}",
        output.stdout
    );
}

#[test]
fn html_output_is_a_table() {
    let server = MockServer::start();
    let output = run_binary(&server, &["--html"], "SELECT 1;\n");
    server.join();
    let text = binary_stdout(&output);
    assert!(text.contains("<table border=\"1\">"), "{text}");
    assert!(
        text.contains("<th align=\"center\">?column?</th>"),
        "{text}"
    );
    assert!(text.contains("<td align=\"left\">1</td>"), "{text}");
    assert!(text.contains("<p>(1 row)<br />\n</p>"), "{text}");
}

#[test]
fn markdown_output_is_a_table() {
    let server = MockServer::start();
    let output = run_binary(&server, &["--markdown"], "SELECT 1;\n");
    server.join();
    let text = binary_stdout(&output);
    assert!(text.contains("| ?column? |"), "{text}");
    assert!(text.contains("| --- |"), "{text}");
    assert!(text.contains("| 1 |"), "{text}");
    assert!(text.ends_with("(1 row)\n"), "{text}");
}

#[test]
fn pset_format_markdown_renders_a_table() {
    let run = run_script("\\pset format markdown\nSELECT 42 AS answer;\n");
    assert!(!run.had_error, "{}", run.err);
    assert!(run.out.contains("| answer | label |"), "{}", run.out);
    assert!(run.out.contains("| --- | --- |"), "{}", run.out);
    assert!(run.out.contains("| 42 | x |"), "{}", run.out);
}

#[test]
fn error_position_prints_line_and_caret() {
    let run = run_script("SELECT positioned;\n");
    assert!(run.had_error);
    assert!(
        run.err.contains("ERROR:  column \"nope\" does not exist"),
        "{}",
        run.err
    );
    assert!(
        run.err.contains("LINE 1: SELECT positioned;"),
        "{}",
        run.err
    );
    assert!(run.err.contains("^"), "{}", run.err);
}

#[test]
fn verbosity_variable_controls_error_rendering() {
    let terse = run_script("\\set VERBOSITY terse\nSELECT boom;\n");
    assert!(terse.had_error);
    assert_eq!(terse.err.trim(), "ERROR:  relation \"boom\" does not exist");

    let sqlstate = run_script("\\set VERBOSITY sqlstate\nSELECT boom;\n");
    assert!(sqlstate.had_error);
    assert_eq!(sqlstate.err.trim(), "ERROR:  42P01");

    let verbose = run_script("\\set VERBOSITY verbose\nSELECT boom;\n");
    assert!(verbose.had_error);
    assert!(
        verbose
            .err
            .contains("ERROR:  42P01: relation \"boom\" does not exist"),
        "{}",
        verbose.err
    );
}

#[test]
fn single_step_requires_confirmation() {
    let server = MockServer::start();
    let output = run_binary(&server, &["-s"], "SELECT 1;\ny\n");
    let state = Arc::clone(&server.state);
    server.join();
    assert!(output.status.success(), "{}", binary_stderr(&output));
    assert!(binary_stdout(&output).contains("Execute? (y/n)"));
    assert_eq!(state.lock().unwrap().queries, vec!["SELECT 1;".to_owned()]);
}

#[test]
fn single_line_executes_without_a_semicolon() {
    let server = MockServer::start();
    let output = run_binary(&server, &["-S"], "SELECT 1\n");
    let state = Arc::clone(&server.state);
    server.join();
    assert!(output.status.success(), "{}", binary_stderr(&output));
    assert_eq!(state.lock().unwrap().queries, vec!["SELECT 1\n".to_owned()]);
}

#[test]
fn list_flag_lists_databases_and_exits() {
    let server = MockServer::start();
    let output = run_binary(&server, &["-l"], "");
    let state = Arc::clone(&server.state);
    server.join();
    assert!(output.status.success(), "{}", binary_stderr(&output));
    let queries = state.lock().unwrap().queries.clone();
    assert!(
        queries.iter().any(|query| query.contains("pg_database")),
        "{queries:?}"
    );
}

#[test]
fn help_topics_are_available_without_a_connection() {
    let commands = Command::new(env!("CARGO_BIN_EXE_psql"))
        .arg("--help=commands")
        .output()
        .expect("run psql");
    let text = String::from_utf8_lossy(&commands.stdout);
    assert!(text.contains("General"), "{text}");
    assert!(text.contains("\\dt"), "{text}");

    let variables = Command::new(env!("CARGO_BIN_EXE_psql"))
        .arg("--help=variables")
        .output()
        .expect("run psql");
    let text = String::from_utf8_lossy(&variables.stdout);
    assert!(text.contains("ON_ERROR_STOP"), "{text}");
    assert!(text.contains("SQLSTATE"), "{text}");
}
