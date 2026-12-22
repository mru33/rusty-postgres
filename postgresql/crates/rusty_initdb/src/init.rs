//! Cluster bootstrap: from parsed options to a complete data directory.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use rusty_catalog::{Catalog, CatalogError, RoleEntry};
use rusty_wal::{ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, TimelineId};

use crate::cli::{AuthMethod, Command, Encoding, Options, parse};
use crate::config::{Locale, pg_hba_conf, pg_ident_conf, postgresql_auto_conf, postgresql_conf};
use crate::error::InitdbError;
use crate::layout::{
    FILE_MODE, VERSION_FILE, create_data_directory, create_subdirectories, resolve_data_directory,
    set_mode, write_file,
};
use crate::scram::{SCRAM_ITERATIONS, generate_verifier, random_salt};
use crate::snapshot::{CatalogSnapshot, CredentialRecord, path_in, write_snapshot};

/// On-disk format version stored in `PG_VERSION`.
///
/// This is the version of the cluster layout, not the release version of the
/// software.
pub const CLUSTER_FORMAT_VERSION: &str = "0.1";
/// Name of the control file inside `global/`.
pub const CONTROL_FILE_NAME: &str = "pg_control";

/// A short description of the cluster that was created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitSummary {
    /// The absolute data directory.
    pub pgdata: PathBuf,
    /// The cluster identifier stored in `pg_control` and the snapshot.
    pub system_identifier: u64,
    /// The superuser name.
    pub username: String,
    /// The database encoding.
    pub encoding: Encoding,
    /// Authentication method for local socket connections.
    pub auth_local: AuthMethod,
    /// Authentication method for TCP/IP connections.
    pub auth_host: AuthMethod,
    /// Whether a password verifier was stored.
    pub password_set: bool,
}

/// What [`run`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A data directory was created.
    Initialized(InitSummary),
    /// The help text was printed.
    HelpPrinted,
    /// The version line was printed.
    VersionPrinted,
}

/// Parses `args` and either prints help/version or initializes a cluster.
///
/// `args` excludes the program name. `input` is read for `-W`, `out` receives
/// normal output and `err` receives prompts and warnings.
pub fn run<I>(
    args: I,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<Outcome, InitdbError>
where
    I: IntoIterator<Item = OsString>,
{
    match parse(args)? {
        Command::Help => {
            write!(out, "{}", crate::cli::HELP)
                .map_err(|error| InitdbError::io("<stdout>", error))?;
            Ok(Outcome::HelpPrinted)
        }
        Command::Version => {
            writeln!(out, "{}", crate::cli::version())
                .map_err(|error| InitdbError::io("<stdout>", error))?;
            Ok(Outcome::VersionPrinted)
        }
        Command::Run(options) => initialize(&options, input, out, err).map(Outcome::Initialized),
    }
}

/// Creates and bootstraps a data directory.
///
/// The directory is created with [`crate::layout::DATA_DIR_MODE`] permissions.
/// A non-empty directory is refused unless `options.force` is set. If the
/// directory did not exist and a later step fails, the partial directory is
/// removed again.
pub fn initialize(
    options: &Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<InitSummary, InitdbError> {
    let pgdata = resolve_data_directory(&options.pgdata)?;
    let password = if options.pwprompt {
        Some(read_password(input, err)?)
    } else {
        None
    };
    let existed = pgdata.exists();
    create_data_directory(&pgdata, options.force, err)?;
    let result = populate(&pgdata, options, password.as_deref(), out, err);
    if result.is_err() && !existed {
        let _ = fs::remove_dir_all(&pgdata);
    }
    result
}

fn populate(
    pgdata: &Path,
    options: &Options,
    password: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<InitSummary, InitdbError> {
    create_subdirectories(pgdata)?;

    let system_identifier = new_system_identifier(pgdata);
    let username = options.username.clone().unwrap_or_else(default_username);
    let mut catalog = Catalog::bootstrap()?;
    ensure_role(&mut catalog, &username)?;

    let credentials = match password {
        Some(password) => {
            if password.contains('\0') {
                return Err(InitdbError::InvalidOption(
                    "the password must not contain a NUL byte".to_owned(),
                ));
            }
            let verifier = generate_verifier(password, &random_salt(), SCRAM_ITERATIONS);
            vec![CredentialRecord {
                role: username.clone(),
                verifier,
            }]
        }
        None => Vec::new(),
    };

    let snapshot = CatalogSnapshot::from_catalog(&catalog, system_identifier, credentials);
    write_snapshot(&path_in(pgdata), &snapshot)?;

    write_file(
        &pgdata.join(VERSION_FILE),
        format!("{CLUSTER_FORMAT_VERSION}\n").as_bytes(),
    )?;

    let locale = Locale::from_environment(options.no_locale);
    write_file(
        &pgdata.join("postgresql.conf"),
        postgresql_conf(options, &locale).as_bytes(),
    )?;
    write_file(
        &pgdata.join("postgresql.auto.conf"),
        postgresql_auto_conf().as_bytes(),
    )?;
    write_file(
        &pgdata.join("pg_hba.conf"),
        pg_hba_conf(options.auth_local, options.auth_host).as_bytes(),
    )?;
    write_file(&pgdata.join("pg_ident.conf"), pg_ident_conf().as_bytes())?;

    let control_path = pgdata.join("global").join(CONTROL_FILE_NAME);
    ControlFile::new(system_identifier, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
        .with_state(ControlFileState::ShutDown)
        .write_atomic(&control_path)?;
    set_mode(&control_path, FILE_MODE).map_err(|error| InitdbError::io(&control_path, error))?;

    if options.auth_host == AuthMethod::ScramSha256 && password.is_none() {
        writeln!(
            err,
            "warning: TCP/IP connections require scram-sha-256 but no password was set;\n\
             assign one before clients can log in over TCP"
        )
        .map_err(|error| InitdbError::io("<stderr>", error))?;
    }

    writeln!(
        out,
        "The database cluster will be initialized with this configuration:\n\
         \x20 Data directory: {}\n\
         \x20 Encoding: {}\n\
         \x20 Superuser: {}\n\
         \x20 Local authentication: {}\n\
         \x20 TCP/IP authentication: {}\n\
         \x20 Password: {}\n\
         \n\
         Success. You can now start the database server.",
        pgdata.display(),
        options.encoding.as_str(),
        username,
        options.auth_local.as_str(),
        options.auth_host.as_str(),
        if password.is_some() { "set" } else { "not set" },
    )
    .map_err(|error| InitdbError::io("<stdout>", error))?;

    Ok(InitSummary {
        pgdata: pgdata.to_path_buf(),
        system_identifier,
        username,
        encoding: options.encoding,
        auth_local: options.auth_local,
        auth_host: options.auth_host,
        password_set: password.is_some(),
    })
}

fn ensure_role(catalog: &mut Catalog, username: &str) -> Result<(), InitdbError> {
    match catalog.role(username) {
        Ok(_) => Ok(()),
        Err(CatalogError::NotFound(_)) => {
            let oid = catalog.allocate_oid()?;
            catalog.add_role(
                RoleEntry::new(oid, username)?
                    .with_superuser(true)
                    .with_login(true),
            )?;
            Ok(())
        }
        Err(error) => Err(InitdbError::Catalog(error)),
    }
}

/// Reads the superuser password from `input`.
///
/// Exactly one line is read and its trailing newline is removed. An empty line
/// or end of input is an error. The prompt is written to `err`; callers that
/// run on a terminal should note that the text is echoed because terminal echo
/// control is not available here.
pub fn read_password(input: &mut dyn BufRead, err: &mut dyn Write) -> Result<String, InitdbError> {
    write!(err, "Enter new superuser password: ")
        .and_then(|()| err.flush())
        .map_err(|error| InitdbError::io("<stderr>", error))?;
    let mut line = String::new();
    let read = input
        .read_line(&mut line)
        .map_err(|error| InitdbError::io("<stdin>", error))?;
    if read == 0 {
        return Err(InitdbError::InvalidOption(
            "no password was provided on standard input".to_owned(),
        ));
    }
    let password = line.trim_end_matches(['\r', '\n']).to_owned();
    if password.is_empty() {
        return Err(InitdbError::InvalidOption(
            "the password must not be empty".to_owned(),
        ));
    }
    Ok(password)
}

/// Returns the current operating-system user name.
///
/// `USER`, `LOGNAME` and `USERNAME` are consulted in that order. When none is
/// set, as in a bare container, the name `postgres` is used.
pub fn default_username() -> String {
    for variable in ["USER", "LOGNAME", "USERNAME"] {
        if let Ok(value) = std::env::var(variable)
            && !value.is_empty()
        {
            return value;
        }
    }
    "postgres".to_owned()
}

/// Refuses to continue when running as `root`.
///
/// Files created by `root` would be unusable by the unprivileged server
/// process, so the `initdb` binary checks this before doing any work. On Linux
/// the effective uid comes from `/proc/self/status`; elsewhere `EUID` is used
/// when present.
pub fn check_running_user() -> Result<(), InitdbError> {
    if effective_uid() == Some(0) {
        Err(InitdbError::RunningAsRoot)
    } else {
        Ok(())
    }
}

fn effective_uid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("Uid:"))?;
        line.split_whitespace().nth(2)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("EUID")
            .ok()
            .and_then(|value| value.parse().ok())
    }
}

/// Derives a cluster identifier from the data directory, the current time and
/// the process id.
///
/// The value only has to distinguish clusters, not resist guessing.
pub fn new_system_identifier(seed: &Path) -> u64 {
    let mut hash = fnv1a(b"rusty-postgres", 0xcbf2_9ce4_8422_2325);
    hash = fnv1a(seed.to_string_lossy().as_bytes(), hash);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    hash = fnv1a(&nanos.to_le_bytes(), hash);
    hash = fnv1a(&std::process::id().to_le_bytes(), hash);
    let mixed = mix64(hash);
    if mixed == 0 { 1 } else { mixed }
}

fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn mix64(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    value ^= value >> 33;
    value = value.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    value ^ (value >> 33)
}

#[cfg(test)]
mod tests {
    use super::{default_username, new_system_identifier, read_password};
    use crate::layout::DATA_DIRECTORIES;
    use std::io::Cursor;
    use std::path::Path;

    #[test]
    fn system_identifiers_are_nonzero_and_seed_sensitive() {
        let first = new_system_identifier(Path::new("/tmp/a"));
        let second = new_system_identifier(Path::new("/tmp/b"));
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second);
    }

    #[test]
    fn default_username_is_never_empty() {
        assert!(!default_username().is_empty());
    }

    #[test]
    fn passwords_are_read_from_stdin_without_the_newline() {
        let mut input = Cursor::new(b"secret\r\n".to_vec());
        let mut err = Vec::new();
        assert_eq!(read_password(&mut input, &mut err).unwrap(), "secret");
        assert!(String::from_utf8(err).unwrap().contains("password"));
    }

    #[test]
    fn empty_or_missing_passwords_are_rejected() {
        let mut err = Vec::new();
        let mut empty = Cursor::new(b"\n".to_vec());
        assert!(read_password(&mut empty, &mut err).is_err());
        let mut missing = Cursor::new(Vec::new());
        assert!(read_password(&mut missing, &mut err).is_err());
    }

    #[test]
    fn layout_lists_the_expected_subdirectories() {
        for name in [
            "base",
            "global",
            "pg_wal",
            "pg_xact",
            "pg_tblspc",
            "pg_stat",
        ] {
            assert!(DATA_DIRECTORIES.contains(&name));
        }
    }
}
