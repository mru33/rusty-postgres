//! End-to-end tests for `initdb` in unique temporary directories.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_initdb::{
    AuthMethod, CatalogSnapshot, DATA_DIRECTORIES, InitdbError, Options, Outcome, SNAPSHOT_FILE,
    initialize, read_snapshot, resolve_data_directory, run,
};
use rusty_wal::{ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, TimelineId};

/// A temporary directory that removes itself when the test ends.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rusty_initdb_{label}_{}_{sequence}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temporary directory");
        Self { path }
    }

    fn data_dir(&self) -> PathBuf {
        self.path.join("data")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_init(
    options: &Options,
    stdin: &[u8],
) -> (
    Result<rusty_initdb::InitSummary, InitdbError>,
    String,
    String,
) {
    let mut input = Cursor::new(stdin.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = initialize(options, &mut input, &mut out, &mut err);
    (
        result,
        String::from_utf8(out).expect("stdout is UTF-8"),
        String::from_utf8(err).expect("stderr is UTF-8"),
    )
}

fn initialize_ok(options: &Options) -> rusty_initdb::InitSummary {
    let (result, _out, err) = run_init(options, b"");
    result.unwrap_or_else(|error| panic!("initdb failed: {error}\nstderr: {err}"))
}

fn snapshot_of(data: &Path) -> CatalogSnapshot {
    read_snapshot(&data.join("global").join(SNAPSHOT_FILE)).expect("read snapshot")
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

#[test]
fn creates_the_full_directory_layout() {
    let temp = TempDir::new("layout");
    let data = temp.data_dir();
    let summary = initialize_ok(&Options::with_pgdata(&data));
    assert_eq!(summary.pgdata, data);
    for name in DATA_DIRECTORIES {
        assert!(data.join(name).is_dir(), "missing directory {name}");
    }
    for name in [
        "PG_VERSION",
        "pg_hba.conf",
        "pg_ident.conf",
        "postgresql.conf",
        "postgresql.auto.conf",
    ] {
        assert!(data.join(name).is_file(), "missing file {name}");
    }
    assert!(data.join("global").join("pg_control").is_file());
    assert!(data.join("global").join(SNAPSHOT_FILE).is_file());
}

#[cfg(unix)]
#[test]
fn data_directories_are_private() {
    let temp = TempDir::new("dir_modes");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    assert_eq!(mode(&data), 0o700);
    for name in DATA_DIRECTORIES {
        assert_eq!(mode(&data.join(name)), 0o700, "mode of {name}");
    }
}

#[cfg(unix)]
#[test]
fn data_files_are_private() {
    let temp = TempDir::new("file_modes");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    for name in [
        "PG_VERSION",
        "pg_hba.conf",
        "pg_ident.conf",
        "postgresql.conf",
        "postgresql.auto.conf",
    ] {
        assert_eq!(mode(&data.join(name)), 0o600, "mode of {name}");
    }
    assert_eq!(mode(&data.join("global").join("pg_control")), 0o600);
    assert_eq!(mode(&data.join("global").join(SNAPSHOT_FILE)), 0o600);
}

#[test]
fn refuses_a_non_empty_directory_without_force() {
    let temp = TempDir::new("non_empty");
    let data = temp.data_dir();
    fs::create_dir_all(&data).expect("create data dir");
    fs::write(data.join("keep-me"), b"user data").expect("write marker");
    let (result, _out, _err) = run_init(&Options::with_pgdata(&data), b"");
    assert!(matches!(result, Err(InitdbError::DirectoryNotEmpty(_))));
    assert!(data.join("keep-me").is_file());
}

#[test]
fn force_proceeds_in_a_non_empty_directory_and_warns() {
    let temp = TempDir::new("force");
    let data = temp.data_dir();
    fs::create_dir_all(&data).expect("create data dir");
    fs::write(data.join("keep-me"), b"user data").expect("write marker");
    let mut options = Options::with_pgdata(&data);
    options.force = true;
    let (result, _out, err) = run_init(&options, b"");
    assert!(result.is_ok());
    assert!(err.contains("warning"));
    assert!(data.join("keep-me").is_file());
}

#[test]
fn an_existing_empty_directory_is_accepted() {
    let temp = TempDir::new("empty_existing");
    let data = temp.data_dir();
    fs::create_dir_all(&data).expect("create data dir");
    initialize_ok(&Options::with_pgdata(&data));
    assert!(data.join("global").join(SNAPSHOT_FILE).is_file());
}

#[test]
fn a_second_run_is_refused() {
    let temp = TempDir::new("idempotence");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let (result, _out, _err) = run_init(&Options::with_pgdata(&data), b"");
    assert!(matches!(result, Err(InitdbError::DirectoryNotEmpty(_))));
}

#[test]
fn snapshot_roundtrips_from_disk() {
    let temp = TempDir::new("snapshot");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let snapshot = snapshot_of(&data);
    let bytes = fs::read(data.join("global").join(SNAPSHOT_FILE)).expect("read snapshot bytes");
    assert_eq!(CatalogSnapshot::decode(&bytes).expect("decode"), snapshot);
    let names: Vec<&str> = snapshot
        .databases
        .iter()
        .map(|database| database.name.as_str())
        .collect();
    for expected in ["template0", "template1", "postgres"] {
        assert!(names.contains(&expected), "missing database {expected}");
    }
    assert!(snapshot.roles.iter().any(|role| role.name == "postgres"));
}

#[test]
fn snapshot_corruption_is_detected() {
    let temp = TempDir::new("corrupt");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let path = data.join("global").join(SNAPSHOT_FILE);
    let mut bytes = fs::read(&path).expect("read snapshot");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    assert!(CatalogSnapshot::decode(&bytes).is_err());
}

#[test]
fn control_file_is_written_and_matches_the_snapshot() {
    let temp = TempDir::new("control");
    let data = temp.data_dir();
    let summary = initialize_ok(&Options::with_pgdata(&data));
    let control = ControlFile::read(data.join("global").join("pg_control")).expect("read control");
    assert_eq!(control.system_identifier, summary.system_identifier);
    assert_eq!(
        control.system_identifier,
        snapshot_of(&data).system_identifier
    );
    assert_eq!(control.timeline, TimelineId::FIRST);
    assert_eq!(control.wal_segment_size, DEFAULT_SEGMENT_SIZE);
    assert_eq!(control.state, ControlFileState::ShutDown);
}

#[test]
fn version_file_records_the_cluster_format() {
    let temp = TempDir::new("version");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let version = fs::read_to_string(data.join("PG_VERSION")).expect("read PG_VERSION");
    assert_eq!(
        version,
        format!("{}\n", rusty_initdb::CLUSTER_FORMAT_VERSION)
    );
}

#[test]
fn generated_configuration_has_secure_settings() {
    let temp = TempDir::new("config");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let conf = fs::read_to_string(data.join("postgresql.conf")).expect("read postgresql.conf");
    for expected in [
        "listen_addresses = 'localhost'",
        "port = 5432",
        "max_connections = 100",
        "shared_buffers = 128MB",
        "password_encryption = scram-sha-256",
        "log_destination = 'stderr'",
    ] {
        assert!(conf.contains(expected), "missing {expected}");
    }
    let auto_conf = fs::read_to_string(data.join("postgresql.auto.conf")).expect("read auto conf");
    assert!(
        auto_conf
            .lines()
            .all(|line| line.starts_with('#') || line.is_empty())
    );
}

#[test]
fn default_hba_trusts_local_and_challenges_tcp() {
    let temp = TempDir::new("hba");
    let data = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&data));
    let hba = fs::read_to_string(data.join("pg_hba.conf")).expect("read pg_hba.conf");
    assert!(hba.contains("local   all             all                                     trust"));
    assert_eq!(hba.matches("scram-sha-256").count(), 2);
    assert!(hba.contains("127.0.0.1/32"));
    assert!(hba.contains("::1/128"));
}

#[test]
fn auth_trust_removes_password_challenges() {
    let temp = TempDir::new("hba_trust");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.auth_host = AuthMethod::Trust;
    initialize_ok(&options);
    let hba = fs::read_to_string(data.join("pg_hba.conf")).expect("read pg_hba.conf");
    assert!(!hba.contains("scram-sha-256"));
    assert_eq!(hba.matches("trust").count(), 3);
}

#[test]
fn a_password_creates_a_scram_credential_without_storing_the_plaintext() {
    let temp = TempDir::new("password");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.username = Some("alice".to_owned());
    options.pwprompt = true;
    let (result, _out, _err) = run_init(&options, b"correct horse battery staple\n");
    assert!(result.expect("initdb succeeds").password_set);
    let snapshot = snapshot_of(&data);
    assert_eq!(snapshot.credentials.len(), 1);
    let credential = &snapshot.credentials[0];
    assert_eq!(credential.role, "alice");
    assert!(credential.verifier.starts_with("SCRAM-SHA-256$4096:"));
    assert!(!credential.verifier.contains("correct horse"));
}

#[test]
fn no_password_leaves_credentials_empty_and_warns_about_tcp() {
    let temp = TempDir::new("no_password");
    let data = temp.data_dir();
    let (result, _out, err) = run_init(&Options::with_pgdata(&data), b"");
    assert!(!result.expect("initdb succeeds").password_set);
    assert!(snapshot_of(&data).credentials.is_empty());
    assert!(err.contains("warning"));
}

#[test]
fn the_requested_superuser_is_added_to_the_catalog() {
    let temp = TempDir::new("username");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.username = Some("alice".to_owned());
    let summary = initialize_ok(&options);
    assert_eq!(summary.username, "alice");
    let snapshot = snapshot_of(&data);
    let alice = snapshot
        .roles
        .iter()
        .find(|role| role.name == "alice")
        .expect("alice role");
    assert!(alice.superuser);
    assert!(alice.login);
}

#[test]
fn relative_paths_are_made_absolute() {
    let resolved = resolve_data_directory(Path::new("relative/dir")).expect("resolve");
    assert!(resolved.is_absolute());
    assert!(resolved.ends_with("relative/dir"));
}

#[test]
fn an_empty_path_is_rejected() {
    let (result, _out, _err) = run_init(&Options::with_pgdata(""), b"");
    assert!(matches!(result, Err(InitdbError::InvalidPath(_))));
}

#[cfg(unix)]
#[test]
fn a_path_with_a_nul_byte_is_rejected() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let path = PathBuf::from(OsString::from_vec(b"/tmp/rusty\0initdb".to_vec()));
    let (result, _out, _err) = run_init(&Options::with_pgdata(path), b"");
    assert!(matches!(result, Err(InitdbError::InvalidPath(_))));
}

#[test]
fn a_failed_run_removes_the_partial_directory() {
    let temp = TempDir::new("cleanup");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.pwprompt = true;
    let (result, _out, _err) = run_init(&options, b"bad\0password\n");
    assert!(matches!(result, Err(InitdbError::InvalidOption(_))));
    assert!(!data.exists(), "partial data directory was not removed");
}

#[test]
fn run_prints_help_and_version() {
    let mut input = Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let help = run(
        [std::ffi::OsString::from("--help")],
        &mut input,
        &mut out,
        &mut err,
    )
    .expect("help");
    assert_eq!(help, Outcome::HelpPrinted);
    assert!(String::from_utf8(out).expect("stdout").contains("Usage:"));
    let mut out = Vec::new();
    let version = run(
        [std::ffi::OsString::from("--version")],
        &mut input,
        &mut out,
        &mut err,
    )
    .expect("version");
    assert_eq!(version, Outcome::VersionPrinted);
    assert!(
        String::from_utf8(out)
            .expect("stdout")
            .contains("initdb (Rusty PostgreSQL)")
    );
}

#[test]
fn run_initializes_through_the_public_entry_point() {
    let temp = TempDir::new("run");
    let data = temp.data_dir();
    let mut input = Cursor::new(b"hunter2\n".to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let outcome = run(
        [
            std::ffi::OsString::from("-D"),
            data.clone().into_os_string(),
            std::ffi::OsString::from("-U"),
            std::ffi::OsString::from("alice"),
            std::ffi::OsString::from("-W"),
        ],
        &mut input,
        &mut out,
        &mut err,
    )
    .expect("run initdb");
    let Outcome::Initialized(summary) = outcome else {
        panic!("expected an initialized outcome");
    };
    assert_eq!(summary.username, "alice");
    assert!(summary.password_set);
    assert!(data.join("global").join("pg_control").is_file());
}
