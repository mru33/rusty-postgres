//! Tests for `pg_checksums`, `pg_resetwal` and the new `initdb` options.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_initdb::{
    ClusterControl, METADATA_FILE, Options, ResetOptions, SyncMethod, initialize, relation_files,
    reset_wal,
};
use rusty_storage::{PAGE_SIZE, Page};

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
            "rusty_initdb_maint_{label}_{}_{sequence}_{nanos}",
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

fn initialize_with(options: &Options) {
    let mut input = std::io::Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    initialize(options, &mut input, &mut out, &mut err)
        .unwrap_or_else(|error| panic!("initdb failed: {error}"));
}

fn binary(name: &str, arguments: &[&str]) -> Output {
    let path = match name {
        "pg_checksums" => env!("CARGO_BIN_EXE_pg_checksums"),
        "pg_resetwal" => env!("CARGO_BIN_EXE_pg_resetwal"),
        other => panic!("unknown binary {other}"),
    };
    Command::new(path)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("run {name}: {error}"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn first_page(path: &Path) -> Vec<u8> {
    fs::read(path).expect("read relation file")[..PAGE_SIZE].to_vec()
}

/// Corrupts one byte of the first non-empty page of the first relation file.
fn corrupt_a_page(data: &Path) -> PathBuf {
    for path in relation_files(data).expect("relation files") {
        let bytes = fs::read(&path).expect("read relation");
        if bytes.len() >= PAGE_SIZE && bytes[..PAGE_SIZE].iter().any(|byte| *byte != 0) {
            let mut bytes = bytes;
            bytes[100] ^= 0xFF;
            // Make the stored checksum non-zero and wrong, so `--enable`
            // treats the page as damaged rather than merely unchecksummed.
            bytes[8..10].copy_from_slice(&[0xAB, 0xCD]);
            fs::write(&path, bytes).expect("write relation");
            return path;
        }
    }
    panic!("no non-empty relation page found");
}

#[test]
fn checksums_check_accepts_a_clean_cluster() {
    let temp = TempDir::new("check_clean");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let output = binary("pg_checksums", &["--check", "-D", data.to_str().unwrap()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("Checksums are correct"));
}

#[test]
fn checksums_detect_a_bad_page() {
    let temp = TempDir::new("check_bad");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let path = corrupt_a_page(&data);
    let output = binary("pg_checksums", &["--check", "-D", data.to_str().unwrap()]);
    assert!(!output.status.success());
    let text = stdout(&output);
    let path_text = path.display().to_string();
    assert!(text.contains("bad checksum in file"), "{text}");
    assert!(text.contains(path_text.as_str()), "{text}");
    assert!(text.contains("block 0"), "{text}");
    assert!(text.contains("Checksum verification failed"));
}

#[test]
fn checksums_enable_and_disable_roundtrip() {
    let temp = TempDir::new("enable_disable");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.data_checksums = false;
    initialize_with(&options);
    assert!(!ClusterControl::read(&data).unwrap().data_checksums());

    // A page with a non-zero body but a cleared checksum must be filled in.
    let source = relation_files(&data)
        .unwrap()
        .into_iter()
        .find(|path| {
            let bytes = fs::read(path).unwrap_or_default();
            bytes.len() >= PAGE_SIZE && bytes[..PAGE_SIZE].iter().any(|byte| *byte != 0)
        })
        .expect("a non-empty relation page");
    let mut page = first_page(&source);
    page[8..10].copy_from_slice(&[0, 0]);
    let synthetic = data.join("base").join("1").join("999999");
    fs::write(&synthetic, &page).unwrap();

    let enabled = binary("pg_checksums", &["--enable", "-D", data.to_str().unwrap()]);
    assert!(enabled.status.success(), "stderr: {}", stderr(&enabled));
    assert!(stdout(&enabled).contains("successfully enabled"));
    assert!(ClusterControl::read(&data).unwrap().data_checksums());

    let checked = binary("pg_checksums", &["--check", "-D", data.to_str().unwrap()]);
    assert!(checked.status.success(), "stdout: {}", stdout(&checked));

    let disabled = binary("pg_checksums", &["--disable", "-D", data.to_str().unwrap()]);
    assert!(disabled.status.success());
    assert!(!ClusterControl::read(&data).unwrap().data_checksums());

    let refused = binary("pg_checksums", &["--check", "-D", data.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("data checksums are disabled"));
}

#[test]
fn checksums_enable_refuses_an_already_bad_page() {
    let temp = TempDir::new("enable_bad");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.data_checksums = false;
    initialize_with(&options);
    corrupt_a_page(&data);
    let output = binary("pg_checksums", &["--enable", "-D", data.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("invalid checksums"));
    assert!(!ClusterControl::read(&data).unwrap().data_checksums());
}

#[test]
fn checksums_verbose_lists_relation_files() {
    let temp = TempDir::new("verbose");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let output = binary(
        "pg_checksums",
        &["--check", "-v", "-D", data.to_str().unwrap()],
    );
    assert!(output.status.success());
    assert!(stdout(&output).contains("pages"));
}

#[test]
fn resetwal_refuses_a_corrupt_control_file_without_force() {
    let temp = TempDir::new("reset_force");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    fs::write(data.join("global").join("pg_control"), b"garbage").unwrap();
    let refused = binary("pg_resetwal", &["-D", data.to_str().unwrap()]);
    assert!(!refused.status.success());
    let forced = binary("pg_resetwal", &["-f", "-D", data.to_str().unwrap()]);
    assert!(forced.status.success(), "stderr: {}", stderr(&forced));
    assert!(ClusterControl::read(&data).is_ok());
}

#[test]
fn resetwal_applies_next_xid_and_oid() {
    let temp = TempDir::new("reset_ids");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let output = binary(
        "pg_resetwal",
        &["-x", "500", "-o", "20000", "-D", data.to_str().unwrap()],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let meta = rusty_catalog::meta::read_meta(&data).expect("read catalog.meta");
    assert_eq!(meta.next_xid, 500);
    assert_eq!(meta.next_oid.value(), 20000);
    let text = stdout(&output);
    assert!(text.contains("Next transaction ID:"));
    assert!(text.contains("500"));
    assert!(text.contains("Next OID:"));
}

#[test]
fn resetwal_sets_the_next_wal_file() {
    let temp = TempDir::new("reset_wal_file");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let name = "000000010000000000000002";
    let output = binary("pg_resetwal", &["-l", name, "-D", data.to_str().unwrap()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let control = ClusterControl::read(&data).unwrap();
    let expected = 2 * rusty_wal::DEFAULT_SEGMENT_SIZE;
    assert_eq!(control.control().checkpoint_lsn.as_u64(), expected);
    assert_eq!(control.control().redo_lsn.as_u64(), expected);
    let segment = data.join("pg_wal").join(name);
    assert_eq!(
        fs::metadata(&segment).expect("segment").len(),
        rusty_wal::DEFAULT_SEGMENT_SIZE
    );
}

#[test]
fn resetwal_clears_the_old_wal_directory() {
    let temp = TempDir::new("reset_wal_dir");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let stale = data.join("pg_wal").join("000000010000000000000005");
    fs::write(&stale, b"stale").unwrap();
    let name = "000000010000000000000003";
    let output = binary("pg_resetwal", &["-l", name, "-D", data.to_str().unwrap()]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(!stale.exists(), "old WAL segment was not removed");
    assert!(data.join("pg_wal").join(name).exists());
}

#[test]
fn resetwal_no_rename_keeps_existing_wal_files() {
    let temp = TempDir::new("reset_no_rename");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    let old = data.join("pg_wal").join("000000010000000000000005");
    fs::write(&old, b"kept").unwrap();
    let output = binary(
        "pg_resetwal",
        &[
            "-n",
            "-l",
            "000000010000000000000001",
            "-D",
            data.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(old.exists(), "--no-rename removed a WAL file");
}

#[test]
fn resetwal_library_rewrites_a_forced_control_file() {
    let temp = TempDir::new("reset_library");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    fs::write(data.join("global").join("pg_control"), b"broken").unwrap();
    assert!(reset_wal(&data, &ResetOptions::default()).is_err());
    let outcome = reset_wal(
        &data,
        &ResetOptions {
            force: true,
            next_xid: Some(42),
            ..ResetOptions::default()
        },
    )
    .expect("forced reset");
    assert_eq!(outcome.next_xid, 42);
    assert_eq!(outcome.wal_segment, "000000010000000000000000");
}

#[test]
fn initdb_set_writes_configuration() {
    let temp = TempDir::new("set");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options
        .settings
        .push(("shared_buffers".to_owned(), "256MB".to_owned()));
    options
        .settings
        .push(("work_mem".to_owned(), "8MB".to_owned()));
    initialize_with(&options);
    let conf = fs::read_to_string(data.join("postgresql.conf")).unwrap();
    assert!(conf.contains("shared_buffers = 256MB"));
    assert!(conf.contains("work_mem = 8MB"));
}

#[test]
fn initdb_no_sync_creates_a_cluster() {
    let temp = TempDir::new("no_sync");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.no_sync = true;
    initialize_with(&options);
    assert!(data.join("PG_VERSION").is_file());
    assert!(data.join("global").join("pg_control").is_file());
    assert!(data.join("global").join(METADATA_FILE).is_file());
}

#[test]
fn initdb_syncfs_creates_a_cluster() {
    let temp = TempDir::new("syncfs");
    let data = temp.data_dir();
    let mut options = Options::with_pgdata(&data);
    options.sync_method = SyncMethod::Syncfs;
    initialize_with(&options);
    assert!(data.join("PG_VERSION").is_file());
    assert!(data.join("global").join("pg_control").is_file());
}

#[test]
fn control_helper_rejects_a_corrupt_file() {
    let temp = TempDir::new("control_helper");
    let data = temp.data_dir();
    initialize_with(&Options::with_pgdata(&data));
    fs::write(data.join("global").join("pg_control"), b"broken").unwrap();
    assert!(ClusterControl::read(&data).is_err());
}

#[test]
fn synthetic_page_helper_keeps_pages_well_formed() {
    let mut page = Page::new();
    page.init();
    page.update_checksum();
    assert!(page.verify_checksum());
    assert_ne!(page.checksum(), 0);
}
