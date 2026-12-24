//! Black-box tests running the real `psql` binary against a real server.
//!
//! Each test initializes a fresh cluster with `rusty_initdb`, starts
//! `rusty_server` on an ephemeral loopback port, and executes
//! `CARGO_BIN_EXE_psql` as a subprocess.

use std::io::{Cursor, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    directory: PathBuf,
    handle: ServerHandle,
}

impl TestServer {
    fn start() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("rusty_psql_server_{}_{}", std::process::id(), id));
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

        let mut config = Config::new();
        config.set("port", "0").expect("ephemeral port");
        config
            .set("listen_addresses", "127.0.0.1")
            .expect("loopback");
        config
            .set("unix_socket_directories", "")
            .expect("no unix socket");
        config
            .set("data_directory", directory.to_str().expect("utf-8 path"))
            .expect("data directory");
        config.set("log_statement", "none").expect("quiet logs");
        let handle = Server::start(config).expect("server starts");
        Self { directory, handle }
    }

    fn port(&self) -> u16 {
        self.handle.port().expect("TCP listener")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_psql"));
        command
            .arg("-X")
            .arg("-h")
            .arg("127.0.0.1")
            .arg("-p")
            .arg(self.port().to_string())
            .arg("-U")
            .arg("postgres")
            .arg("-d")
            .arg("postgres")
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("psql runs")
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("psql spawns");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes()).expect("write stdin");
        }
        child.wait_with_output().expect("psql finishes")
    }

    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.handle.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf-8 stderr")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout(output),
        stderr(output)
    );
}

#[test]
fn command_flag_runs_a_select() {
    let server = TestServer::start();
    let output = server.run(&["-c", "SELECT 1 AS n"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains('n'), "{text}");
    assert!(text.contains('1'), "{text}");
    assert!(text.contains("(1 row)"), "{text}");
}

#[test]
fn piped_stdin_runs_without_prompts() {
    let server = TestServer::start();
    let output = server.run_stdin(&[], "SELECT 1 AS n;\n");
    assert_success(&output);
    let text = stdout(&output);
    assert!(!text.contains("postgres=#"), "prompt leaked: {text}");
    assert!(text.contains("(1 row)"), "{text}");
}

#[test]
fn file_flag_runs_every_statement() {
    let server = TestServer::start();
    let file = server.path().join("script.sql");
    std::fs::write(&file, "SELECT 1 AS a;\nSELECT 2 AS b;\n").expect("write script");
    let output = server.run(&["-f", file.to_str().unwrap()]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains('a'), "{text}");
    assert!(text.contains('b'), "{text}");
    assert_eq!(text.matches("(1 row)").count(), 2, "{text}");
}

#[test]
fn multiple_statements_in_one_command() {
    let server = TestServer::start();
    let output = server.run(&["-c", "SELECT 1 AS a; SELECT 2 AS b;"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains('a'), "{text}");
    assert!(text.contains('b'), "{text}");
    assert_eq!(text.matches("(1 row)").count(), 2, "{text}");
}

#[test]
fn quit_stops_reading_stdin() {
    let server = TestServer::start();
    let output = server.run_stdin(&[], "SELECT 1 AS a;\n\\q\nSELECT 2 AS b;\n");
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains('a'), "{text}");
    assert!(!text.contains('b'), "{text}");
}

#[test]
fn conninfo_reports_the_connection() {
    let server = TestServer::start();
    let output = server.run(&["-c", "\\conninfo"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("database \"postgres\""), "{text}");
    assert!(text.contains("user \"postgres\""), "{text}");
    assert!(text.contains("host \"127.0.0.1\""), "{text}");
    assert!(text.contains("port \""), "{text}");
}

#[test]
fn timing_prints_a_psql_style_line() {
    let server = TestServer::start();
    let output = server.run_stdin(&[], "\\timing\nSELECT 1;\n");
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Timing is on."), "{text}");
    assert!(text.contains("Time: "), "{text}");
    assert!(text.contains(" ms"), "{text}");
}

#[test]
fn expanded_output_shows_records() {
    let server = TestServer::start();
    let output = server.run_stdin(&[], "\\x\nSELECT 1 AS n;\n");
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Expanded display is on."), "{text}");
    assert!(text.contains("-[ RECORD 1 ]"), "{text}");
    assert!(text.contains("n | 1"), "{text}");
}

#[test]
fn echo_and_set_variables() {
    let server = TestServer::start();
    let output = server.run_stdin(&[], "\\set foo bar\n\\echo :foo\n");
    assert_success(&output);
    assert_eq!(stdout(&output).trim(), "bar");
}

#[test]
fn output_modes_match_their_formats() {
    let server = TestServer::start();

    let aligned = server.run(&["-c", "SELECT 1 AS n"]);
    assert_success(&aligned);
    assert!(stdout(&aligned).contains("(1 row)"));

    let unaligned = server.run(&["-A", "-c", "SELECT 1 AS n"]);
    assert_success(&unaligned);
    assert_eq!(stdout(&unaligned), "n\n1\n(1 row)\n");

    let csv = server.run(&["--csv", "-c", "SELECT 1 AS n"]);
    assert_success(&csv);
    assert_eq!(stdout(&csv), "n\n1\n");

    let tuples = server.run(&["-t", "-c", "SELECT 1 AS n"]);
    assert_success(&tuples);
    assert_eq!(stdout(&tuples).trim(), "1");
}

#[test]
fn catalog_commands_work_against_the_server() {
    let server = TestServer::start();
    assert_success(&server.run(&["-c", "CREATE TABLE people (id int, name text)"]));

    let tables = server.run(&["-c", "\\dt"]);
    assert_success(&tables);
    let text = stdout(&tables);
    assert!(text.contains("people"), "{text}");
    assert!(text.contains("public"), "{text}");

    let describe = server.run(&["-c", "\\d people"]);
    assert_success(&describe);
    let text = stdout(&describe);
    assert!(text.contains("id"), "{text}");
    assert!(text.contains("name"), "{text}");

    let databases = server.run(&["-c", "\\l"]);
    assert_success(&databases);
    assert!(stdout(&databases).contains("postgres"));
}

#[test]
fn errors_render_with_sqlstate_variables() {
    let server = TestServer::start();
    let output = server.run(&["-c", "SELECT * FROM missing_table"]);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("ERROR:  "), "{text}");
    assert!(text.contains("missing_table"), "{text}");

    let variables = server.run_stdin(
        &[],
        "SELECT * FROM missing_table;\n\\echo :SQLSTATE :ERROR\n",
    );
    let text = stdout(&variables);
    assert!(text.contains("42P01 true"), "{text}");
}

#[test]
fn exit_codes_are_psql_compatible() {
    let server = TestServer::start();

    let success = server.run(&["-c", "SELECT 1"]);
    assert_eq!(success.status.code(), Some(0));

    let bad_option = server.run(&["-Z"]);
    assert_eq!(bad_option.status.code(), Some(1));
    assert!(stderr(&bad_option).contains("unrecognized option"));

    let listener = TcpListener::bind("127.0.0.1:0").expect("find a free port");
    let free_port = listener.local_addr().unwrap().port();
    drop(listener);
    let refused = Command::new(env!("CARGO_BIN_EXE_psql"))
        .arg("-X")
        .arg("-h")
        .arg("127.0.0.1")
        .arg("-p")
        .arg(free_port.to_string())
        .arg("-U")
        .arg("postgres")
        .arg("-d")
        .arg("postgres")
        .arg("-c")
        .arg("SELECT 1")
        .output()
        .expect("psql runs");
    assert_eq!(refused.status.code(), Some(2));
    assert!(stderr(&refused).contains("connection to server"));
}

#[test]
fn copy_from_and_to_files_round_trip() {
    let server = TestServer::start();
    assert_success(&server.run(&["-c", "CREATE TABLE items (id int, name text)"]));
    let input = server.path().join("items.tsv");
    std::fs::write(&input, "1\tone\n2\ttwo\n").expect("write copy input");
    let copy_in = server.run(&["-c", &format!("\\copy items from '{}'", input.display())]);
    assert_success(&copy_in);

    let output = server.path().join("items-out.tsv");
    let copy_out = server.run(&["-c", &format!("\\copy items to '{}'", output.display())]);
    assert_success(&copy_out);
    let copied = std::fs::read_to_string(&output).expect("read copy output");
    let mut lines: Vec<&str> = copied.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, vec!["1\tone", "2\ttwo"]);
}

#[test]
fn gset_and_watch_work_over_the_connection() {
    let server = TestServer::start();
    let gset = server.run_stdin(&[], "SELECT 41 + 1 AS answer\n\\gset\n\\echo :answer\n");
    assert_success(&gset);
    assert!(stdout(&gset).contains("42"), "{}", stdout(&gset));

    let watch = server.run_stdin(&[], "SELECT 1 AS n\n\\watch 0 2\n");
    assert_success(&watch);
    assert_eq!(stdout(&watch).matches("(1 row)").count(), 2);
}

#[test]
fn output_redirection_and_relative_include() {
    let server = TestServer::start();
    let redirected = server.path().join("redirected.txt");
    let output = server.run_stdin(
        &[],
        &format!(
            "\\o '{}'\nSELECT 1 AS n;\n\\o\nSELECT 2 AS n;\n",
            redirected.display()
        ),
    );
    assert_success(&output);
    let file = std::fs::read_to_string(&redirected).expect("redirected output");
    assert_eq!(file.matches("(1 row)").count(), 1, "{file}");
    assert_eq!(stdout(&output).matches("(1 row)").count(), 1);

    let main = server.path().join("main.sql");
    let child = server.path().join("child.sql");
    std::fs::write(&main, "\\ir child.sql\n").expect("write main");
    std::fs::write(&child, "SELECT 7 AS seven;\n").expect("write child");
    let included = server.run(&["-f", main.to_str().unwrap()]);
    assert_success(&included);
    assert!(stdout(&included).contains("seven"), "{}", stdout(&included));
}

#[test]
fn complete_meta_command_family_works_against_the_server() {
    let server = TestServer::start();
    assert_success(&server.run(&["-c", "CREATE TABLE people (id int, name text)"]));

    let checks: &[(&str, &[&str])] = &[
        ("\\dt", &["people"]),
        ("\\dv", &[]),
        ("\\ds", &[]),
        ("\\di", &[]),
        ("\\dn", &["public"]),
        ("\\du", &["postgres"]),
        ("\\dx", &[]),
        ("\\df", &[]),
        ("\\l", &["postgres", "UTF8"]),
        ("\\d", &["people"]),
        ("\\d people", &["id", "name"]),
    ];
    for (command, expected) in checks {
        let output = server.run(&["-c", command]);
        assert_success(&output);
        let text = stdout(&output);
        for needle in *expected {
            assert!(text.contains(needle), "{command} missing {needle}: {text}");
        }
    }

    let variables = server.run_stdin(
        &[],
        "\\set table people\nSELECT count(*) AS c FROM :table;\n",
    );
    assert_success(&variables);
    assert!(stdout(&variables).contains("0"), "{}", stdout(&variables));

    let gexec = server.run_stdin(&[], "SELECT 'SELECT 7 AS seven;' AS cmd\n\\gexec\n");
    assert_success(&gexec);
    assert!(stdout(&gexec).contains("seven"), "{}", stdout(&gexec));

    let included_file = server.path().join("included.sql");
    std::fs::write(&included_file, "SELECT 9 AS nine;\n").expect("write included file");
    let included = server.run_stdin(&[], &format!("\\i '{}'\n", included_file.display()));
    assert_success(&included);
    assert!(stdout(&included).contains("nine"), "{}", stdout(&included));
}

#[test]
fn all_output_formats_render_against_the_server() {
    let server = TestServer::start();

    let html = server.run(&["--html", "-c", "SELECT 1 AS n, 'x' AS s"]);
    assert_success(&html);
    let text = stdout(&html);
    assert!(text.contains("<th align=\"center\">n</th>"), "{text}");
    assert!(text.contains("<td align=\"right\">1</td>"), "{text}");
    assert!(text.contains("<td align=\"left\">x</td>"), "{text}");
    assert!(text.contains("<p>(1 row)<br />"), "{text}");

    let short_html = server.run(&["-H", "-c", "SELECT 1 AS n"]);
    assert_success(&short_html);
    assert!(stdout(&short_html).contains("<table border=\"1\">"));

    let markdown = server.run(&["--markdown", "-c", "SELECT 1 AS n, 'x' AS s"]);
    assert_success(&markdown);
    let text = stdout(&markdown);
    assert!(text.contains("| n | s |"), "{text}");
    assert!(text.contains("| --- | --- |"), "{text}");
    assert!(text.contains("| 1 | x |"), "{text}");
    assert!(text.ends_with("(1 row)\n"), "{text}");

    let markdown_pset = server.run(&["-P", "format=markdown", "-c", "SELECT 1 AS n"]);
    assert_success(&markdown_pset);
    assert!(
        stdout(&markdown_pset).contains("| n |"),
        "{}",
        stdout(&markdown_pset)
    );

    let markdown_tuples = server.run(&["-P", "format=markdown", "-t", "-c", "SELECT 1 AS n"]);
    assert_success(&markdown_tuples);
    assert_eq!(stdout(&markdown_tuples), "| 1 |\n");
}

#[test]
fn verbosity_and_error_positions_work_against_the_server() {
    let server = TestServer::start();
    let default = server.run(&["-c", "SELECT * FROM missing_table"]);
    assert!(!default.status.success());
    assert!(
        stderr(&default).contains("ERROR:  "),
        "{}",
        stderr(&default)
    );
    assert!(
        stderr(&default).contains("LINE 1: SELECT * FROM missing_table"),
        "{}",
        stderr(&default)
    );
    assert!(stderr(&default).contains('^'), "{}", stderr(&default));

    let sqlstate = server.run_stdin(
        &[],
        "\\set VERBOSITY sqlstate\nSELECT * FROM missing_table;\n",
    );
    assert!(
        stderr(&sqlstate).contains("ERROR:  42P01"),
        "{}",
        stderr(&sqlstate)
    );

    let terse = server.run_stdin(&[], "\\set VERBOSITY terse\nSELECT * FROM missing_table;\n");
    assert!(stderr(&terse).contains("ERROR:  "), "{}", stderr(&terse));
    assert!(!stderr(&terse).contains("LINE 1:"), "{}", stderr(&terse));

    let verbose = server.run_stdin(
        &[],
        "\\set VERBOSITY verbose\nSELECT * FROM missing_table;\n",
    );
    assert!(
        stderr(&verbose).contains("ERROR:  42P01: "),
        "{}",
        stderr(&verbose)
    );
}
