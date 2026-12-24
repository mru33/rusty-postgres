//! Cluster bootstrap: from parsed options to a complete data directory.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use rusty_catalog::{CatalogError, CatalogStore, RoleEntry};

use crate::cli::{AuthMethod, Command, Encoding, Options, parse};
use crate::config::{Locale, pg_hba_conf, pg_ident_conf, postgresql_auto_conf, postgresql_conf};
use crate::error::InitdbError;
use crate::layout::{
    VERSION_FILE, create_data_directory, create_subdirectories, grant_group_access,
    resolve_data_directory, secure_tree, sync_tree, write_file_with_sync,
};
use crate::metadata::{
    CLUSTER_LAYOUT_VERSION, ClusterMetadata, path_in as metadata_path, write_metadata_with_sync,
};
use crate::scram::{SCRAM_ITERATIONS, generate_verifier, random_salt};
use crate::snapshot::{CatalogSnapshot, CredentialRecord, path_in, write_snapshot_with_sync};
use crate::wal;

pub use crate::wal::CONTROL_FILE_NAME;

/// On-disk format version stored in `PG_VERSION`.
///
/// This is the version of the cluster layout, not the release version of the
/// software.
pub const CLUSTER_FORMAT_VERSION: &str = "0.1";
/// Marker left in a pre-existing data directory when bootstrap fails.
///
/// A directory that did not exist before is removed on failure instead. When
/// the directory already existed it cannot be removed safely, so this file
/// signals that its contents are incomplete.
pub const INITDB_PARTIAL_MARKER: &str = "initdb.partial";

const PARTIAL_MARKER_CONTENTS: &[u8] =
    b"initdb did not finish; this directory is incomplete and must not be started\n";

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
    /// Whether heap pages carry data checksums.
    pub data_checksums: bool,
    /// WAL segment size in bytes.
    pub wal_segment_size: u64,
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
/// A non-empty directory is refused unless `options.force` is set. If a later
/// step fails, a directory that did not exist before is removed again; a
/// pre-existing directory keeps an [`INITDB_PARTIAL_MARKER`] file instead,
/// because removing user-owned files would be unsafe.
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
    let marker = pgdata.join(INITDB_PARTIAL_MARKER);
    let result = write_file_with_sync(&marker, PARTIAL_MARKER_CONTENTS, options.sync_writes())
        .and_then(|()| populate(&pgdata, options, password.as_deref(), out, err));
    match result {
        Ok(summary) => {
            let _ = fs::remove_file(&marker);
            Ok(summary)
        }
        Err(error) => {
            if !existed {
                let _ = fs::remove_dir_all(&pgdata);
            }
            Err(error)
        }
    }
}

fn populate(
    pgdata: &Path,
    options: &Options,
    password: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<InitSummary, InitdbError> {
    let sync = options.sync_writes();
    create_subdirectories(pgdata)?;

    let system_identifier = new_system_identifier(pgdata);
    let username = options.username.clone().unwrap_or_else(default_username);

    let mut store = CatalogStore::create(pgdata)?;
    ensure_role(&mut store, &username)?;
    let catalog = store.catalog().clone();
    let catalog_generation = store.generation();
    store.close()?;

    // The catalog writes checksum-less pages; bring them in line with the
    // data-checksum flag that the control file will record.
    if options.data_checksums {
        crate::checksums::enable_pages(pgdata, sync)?;
    }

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

    // The snapshot is transitional: the current server still reads it, while
    // the durable CatalogStore under base/1 is the authoritative catalog.
    let snapshot = CatalogSnapshot::from_catalog(&catalog, system_identifier, credentials);
    write_snapshot_with_sync(&path_in(pgdata), &snapshot, sync)?;

    write_file_with_sync(
        &pgdata.join(VERSION_FILE),
        format!("{CLUSTER_FORMAT_VERSION}\n").as_bytes(),
        sync,
    )?;

    let locale = Locale::for_options(options);
    write_file_with_sync(
        &pgdata.join("postgresql.conf"),
        postgresql_conf(options, &locale).as_bytes(),
        sync,
    )?;
    write_file_with_sync(
        &pgdata.join("postgresql.auto.conf"),
        postgresql_auto_conf().as_bytes(),
        sync,
    )?;
    write_file_with_sync(
        &pgdata.join("pg_hba.conf"),
        pg_hba_conf(options.auth_local, options.auth_host).as_bytes(),
        sync,
    )?;
    write_file_with_sync(
        &pgdata.join("pg_ident.conf"),
        pg_ident_conf().as_bytes(),
        sync,
    )?;
    crate::tls::ensure_tls_certificate(pgdata, sync)?;

    wal::initialize(
        pgdata,
        system_identifier,
        options.data_checksums,
        options.wal_segment_size,
        sync,
    )?;

    let mut feature_flags = Vec::new();
    if options.data_checksums {
        feature_flags.push("data_checksums".to_owned());
    }
    if options.wal_segment_size != rusty_wal::DEFAULT_SEGMENT_SIZE {
        feature_flags.push("wal_segment_size".to_owned());
    }
    if options.allow_group_access {
        feature_flags.push("group_access".to_owned());
    }
    let metadata = ClusterMetadata {
        layout: CLUSTER_LAYOUT_VERSION,
        created_at: unix_seconds(),
        catalog_generation,
        system_identifier,
        data_checksums: options.data_checksums,
        wal_segment_size: options.wal_segment_size,
        encoding: options.encoding.code(),
        locale: locale.messages.clone(),
        catalog_format_version: crate::snapshot::CATALOG_FORMAT_VERSION,
        feature_flags,
    };
    write_metadata_with_sync(&metadata_path(pgdata), &metadata, sync)?;

    secure_tree(pgdata)?;
    if options.allow_group_access {
        grant_group_access(pgdata)?;
    }
    if options.sync_at_end() {
        sync_tree(pgdata)?;
    }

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
         \x20 Locale: {}\n\
         \x20 Data checksums: {}\n\
         \x20 WAL segment size: {} bytes\n\
         \x20 Superuser: {}\n\
         \x20 Local authentication: {}\n\
         \x20 TCP/IP authentication: {}\n\
         \x20 Password: {}\n\
         \n\
         Success. You can now start the database server.",
        pgdata.display(),
        options.encoding.as_str(),
        locale.messages,
        if options.data_checksums { "on" } else { "off" },
        options.wal_segment_size,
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
        data_checksums: options.data_checksums,
        wal_segment_size: options.wal_segment_size,
    })
}

fn ensure_role(store: &mut CatalogStore, username: &str) -> Result<(), InitdbError> {
    match store.catalog().role(username) {
        Ok(_) => Ok(()),
        Err(CatalogError::NotFound(_)) => {
            let oid = store.allocate_oid()?;
            store.add_role(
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

/// Derives a cluster identifier from random bytes, the data directory, the
/// current time and the process id.
///
/// On Unix the random bytes come from `/dev/urandom`. The value only has to
/// distinguish clusters, not resist guessing.
pub fn new_system_identifier(seed: &Path) -> u64 {
    let mut hash = fnv1a(b"rusty-postgres", 0xcbf2_9ce4_8422_2325);
    hash = fnv1a(seed.to_string_lossy().as_bytes(), hash);
    hash = fnv1a(&random_u64().to_le_bytes(), hash);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    hash = fnv1a(&nanos.to_le_bytes(), hash);
    hash = fnv1a(&std::process::id().to_le_bytes(), hash);
    let mixed = mix64(hash);
    if mixed == 0 { 1 } else { mixed }
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn random_u64() -> u64 {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut urandom) = fs::File::open("/dev/urandom") {
            let mut bytes = [0u8; 8];
            if urandom.read_exact(&mut bytes).is_ok() {
                return u64::from_le_bytes(bytes);
            }
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&(nanos as u32).to_le_bytes());
    bytes[4..].copy_from_slice(&std::process::id().to_le_bytes());
    u64::from_le_bytes(bytes)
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
    fn system_identifiers_are_random_across_calls() {
        let seed = Path::new("/tmp/same");
        assert_ne!(new_system_identifier(seed), new_system_identifier(seed));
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
