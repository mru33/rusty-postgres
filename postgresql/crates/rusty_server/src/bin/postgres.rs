//! The `postgres` server binary.
//!
//! Parses the command line, starts the listeners and waits for a shutdown
//! request. Ctrl-C/SIGTERM terminate the process through the default signal
//! disposition; typing `quit` on stdin (or calling the library shutdown
//! handle) performs a graceful stop.

#![forbid(unsafe_code)]

use std::io::{self, BufRead};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use rusty_server::config::{CliAction, USAGE, parse_args};
use rusty_server::server::Server;
use rusty_server::version::version_line;
use rusty_server::{Config, ServerHandle};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let action = parse_args(std::env::args().skip(1)).map_err(|error| error.to_string())?;
    match action {
        CliAction::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CliAction::Version => {
            println!("{}", version_line());
            Ok(())
        }
        CliAction::Run(config) => serve(config),
    }
}

/// Starts the server and blocks until shutdown.
fn serve(config: Config) -> Result<(), String> {
    let handle =
        Server::start(config).map_err(|error| format!("could not start server: {error}"))?;
    if let Some(address) = handle.local_addr() {
        println!("[rusty_server] listening on {address}");
    }
    if let Some(path) = handle.socket_path() {
        println!("[rusty_server] listening on Unix socket {}", path.display());
    }
    println!(
        "[rusty_server] press Ctrl-C to stop, or type \"quit\" on stdin for a graceful shutdown"
    );

    spawn_stdin_watcher(&handle);
    while !handle.is_shutting_down() {
        thread::sleep(Duration::from_millis(50));
    }
    handle.wait();
    Ok(())
}

/// Reads stdin in the background and shuts down on `quit`, `q` or `shutdown`.
///
/// End of input simply stops watching: a server whose stdin is closed keeps
/// running until it receives a signal.
fn spawn_stdin_watcher(handle: &ServerHandle) {
    let shutdown = handle.shutdown_handle();
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) if matches!(line.trim(), "quit" | "q" | "shutdown") => {
                    shutdown.shutdown();
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
}
