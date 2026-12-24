//! The `psql` binary.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use rusty_client::ClientOptions;
use rusty_psql::cli::Cli;
use rusty_psql::format::PrintSettings;
use rusty_psql::help;
use rusty_psql::history::{DEFAULT_HISTORY_MAX, default_history_path};
use rusty_psql::session::{Session, SessionConfig, connect_client, connect_client_mode};
use rusty_psql::terminal::{SttyTerminal, editing_enabled};

const HELP: &str = "\
Usage: psql [OPTION]...

psql is the Rusty PostgreSQL interactive terminal.

Options:
  -h, --host=HOSTNAME       database server host or socket directory
  -p, --port=PORT           database server port (default: 5432)
  -U, --username=USERNAME   database user name
  -d, --dbname=DBNAME       database name to connect to
  -c, --command=COMMAND     run one command (SQL or backslash) and exit
  -f, --file=FILENAME       execute commands from file, then exit
  -l, --list               list available databases, then exit
  -v, --set=NAME=VALUE     set a psql variable
  -X, --no-psqlrc          do not read the startup file (~/.psqlrc)
  -1, --single-transaction run a single transaction for all input
  -a, --echo-all           echo all input lines
  -e, --echo-queries       echo queries sent to the server
  -E, --echo-hidden        echo queries issued by backslash commands
  -s, --single-step        confirm each input line
  -S, --single-line        treat each line as a complete statement
  -n, --no-readline        disable interactive line editing
  -W, --password           force password prompt
  -w, --no-password        never prompt for a password
  -A, --no-align          unaligned table output mode
  -t, --tuples-only       print rows only
  -q, --quiet             quiet mode (no messages)
  -x, --expanded          expanded table output mode
      --csv               CSV (Comma Separated Values) output mode
  -H, --html              HTML table output mode
      --markdown          Markdown table output mode
  -z, --field-separator-zero   set unaligned field separator to a zero byte
  -0, --record-separator-zero  set unaligned record separator to a zero byte
  -P, --pset=VAR[=ARG]     set a printing option (for example pager=off)
      --help[=TOPIC]      show this help (TOPIC: commands, variables, options)
      --version           output version information, then exit

Report bugs to the Rusty PostgreSQL maintainers.
";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let cli = match Cli::parse_from(arguments) {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("psql: error: {error}");
            eprintln!("Try \"psql --help\" for more information.");
            return ExitCode::from(1);
        }
    };

    if cli.show_help {
        match cli.help_topic.as_deref() {
            Some("commands") => print!("{}", help::meta_help()),
            Some("variables") => print!("{}", help::VARIABLES_HELP),
            _ => print!("{HELP}"),
        }
        return ExitCode::SUCCESS;
    }
    if cli.show_version {
        println!("psql (Rusty PostgreSQL) {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let params = cli.resolve_connection(|name| std::env::var(name).ok());
    let mut options = ClientOptions::new(&params.user)
        .with_host(&params.host)
        .with_port(params.port)
        .with_database(&params.database)
        .with_application_name("psql");
    if let Some(password) = &params.password {
        options = options.with_password(password);
    }

    let connection = if cli.no_password {
        connect_client_mode(options, false, false)
    } else {
        connect_client(options, cli.prompt_password)
    };
    let (client, options) = match connection {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!(
                "{}",
                rusty_psql::error::render_connection_error(&params.host, params.port, &error)
            );
            return ExitCode::from(2);
        }
    };

    let mut settings = PrintSettings::default();
    if let Some(format) = cli.format {
        settings.format = format;
    }
    settings.tuples_only = cli.tuples_only;
    settings.quiet = cli.quiet;
    if cli.field_separator_zero {
        settings.field_separator = Some("\0".to_owned());
    }
    if cli.record_separator_zero {
        settings.record_separator = Some("\0".to_owned());
    }
    for (key, value) in &cli.print_options {
        if let Err(message) = settings.apply(key, value) {
            eprintln!("psql: error: {message}");
            return ExitCode::from(1);
        }
    }

    let variables: BTreeMap<String, String> = cli.variables.iter().cloned().collect();
    let stdin_is_terminal = io::stdin().is_terminal();
    let stdout_is_terminal = io::stdout().is_terminal();
    let interactive = cli.actions.is_empty() && stdin_is_terminal;
    let script_stdin = cli.actions.is_empty() && !stdin_is_terminal;
    let term = std::env::var("TERM").ok();
    let use_readline = interactive
        && editing_enabled(
            stdin_is_terminal,
            stdout_is_terminal,
            term.as_deref(),
            cli.no_readline,
        );
    let history_path = if interactive {
        default_history_path(|name| std::env::var(name).ok())
    } else {
        None
    };
    let history_max = std::env::var("HISTSIZE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_HISTORY_MAX);
    let config = SessionConfig {
        settings,
        variables,
        history_path,
        watch_limit: None,
        stdout_is_terminal,
        history_max,
        editor: None,
        echo_all: cli.echo_all,
        echo_queries: cli.echo_queries,
        echo_hidden: cli.echo_hidden,
        single_step: cli.single_step,
        single_line: cli.single_line,
    };
    let mut session = Session::new(client, options, config);

    let mut out = io::stdout();
    let mut err = io::stderr();

    if cli.list_databases {
        let ok = session
            .run_command("\\l", &mut out, &mut err)
            .unwrap_or(false);
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    if !cli.no_psqlrc {
        run_startup_file(&mut session, &mut out, &mut err);
    }

    let failed = if interactive {
        if use_readline {
            match SttyTerminal::open() {
                Ok(Some(mut terminal)) => {
                    match session.run_interactive_editor(&mut terminal, &mut out, &mut err) {
                        Ok(()) => false,
                        Err(error) => {
                            let _ = writeln!(err, "psql: error: {error}");
                            true
                        }
                    }
                }
                _ => run_simple_interactive(&mut session, &mut out, &mut err),
            }
        } else {
            run_simple_interactive(&mut session, &mut out, &mut err)
        }
    } else if cli.single_transaction {
        if !session
            .run_command("BEGIN", &mut out, &mut err)
            .unwrap_or(false)
        {
            true
        } else {
            let failed = run_input(&mut session, &cli, script_stdin, &mut out, &mut err);
            let end = if failed { "ROLLBACK" } else { "COMMIT" };
            let _ = session.run_command(end, &mut out, &mut err);
            failed
        }
    } else {
        run_input(&mut session, &cli, script_stdin, &mut out, &mut err)
    };

    if failed {
        if session.on_error_stop() {
            ExitCode::from(3)
        } else {
            ExitCode::from(1)
        }
    } else {
        ExitCode::SUCCESS
    }
}

fn run_simple_interactive(
    session: &mut Session,
    out: &mut impl Write,
    err: &mut impl Write,
) -> bool {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    match session.run_interactive(&mut input, out, err) {
        Ok(()) => false,
        Err(error) => {
            let _ = writeln!(err, "psql: error: {error}");
            true
        }
    }
}

fn run_input(
    session: &mut Session,
    cli: &Cli,
    script_stdin: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> bool {
    if script_stdin {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        match session.run_script(&mut input, out, err) {
            Ok(had_error) => had_error,
            Err(error) => {
                let _ = writeln!(err, "psql: error: {error}");
                true
            }
        }
    } else {
        run_actions(session, cli, out, err)
    }
}

fn run_startup_file(session: &mut Session, out: &mut impl Write, err: &mut impl Write) {
    let Some(home) = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
    else {
        return;
    };
    let path = Path::new(&home).join(".psqlrc");
    let Ok(contents) = fs::read_to_string(&path) else {
        return;
    };
    let mut cursor = io::Cursor::new(contents);
    let _ = session.run_script(&mut cursor, out, err);
}

fn run_actions(
    session: &mut Session,
    cli: &Cli,
    out: &mut impl Write,
    err: &mut impl Write,
) -> bool {
    let mut failed = false;
    for action in &cli.actions {
        match action {
            rusty_psql::cli::Action::Command(sql) => match session.run_command(sql, out, err) {
                Ok(true) => {}
                Ok(false) => failed = true,
                Err(error) => {
                    let _ = writeln!(err, "psql: error: {error}");
                    failed = true;
                }
            },
            rusty_psql::cli::Action::File(path) if path == Path::new("-") => {
                let mut contents = String::new();
                if let Err(error) = io::stdin().read_to_string(&mut contents) {
                    let _ = writeln!(err, "psql: error: could not read stdin: {error}");
                    failed = true;
                    continue;
                }
                let mut cursor = io::Cursor::new(contents);
                match session.run_script(&mut cursor, out, err) {
                    Ok(had_error) => failed |= had_error,
                    Err(error) => {
                        let _ = writeln!(err, "psql: error: {error}");
                        failed = true;
                    }
                }
            }
            rusty_psql::cli::Action::File(path) => match session.run_file(path, out, err) {
                Ok(had_error) => failed |= had_error,
                Err(error) => {
                    let _ = writeln!(
                        err,
                        "psql: error: could not read file \"{}\": {error}",
                        path.display()
                    );
                    failed = true;
                }
            },
        }
    }
    failed
}
