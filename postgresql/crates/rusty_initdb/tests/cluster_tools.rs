//! Tests for cluster validation, control-data rendering and upgrade checks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_initdb::{
    CLUSTER_FORMAT_VERSION, CLUSTER_LAYOUT_VERSION, ClusterError, ClusterMetadata, ControlData,
    InitdbError, LayoutVersion, METADATA_FILE, METADATA_VERSION, Options, UpgradeAction,
    check_cluster, check_upgrade, first_segment_name_for, initialize, parse_wal_segment_size,
    read_metadata, write_metadata,
};
use rusty_wal::{ControlFile, ControlFileState, Lsn, TimelineId};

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
            "rusty_initdb_tools_{label}_{}_{sequence}_{nanos}",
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

fn initialize_ok(options: &Options) -> rusty_initdb::InitSummary {
    let mut input = std::io::Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    initialize(options, &mut input, &mut out, &mut err)
        .unwrap_or_else(|error| panic!("initdb failed: {error}"))
}

fn sample_metadata(layout: LayoutVersion) -> ClusterMetadata {
    ClusterMetadata {
        layout,
        created_at: 1_700_000_000,
        catalog_generation: 12,
        system_identifier: 42,
        data_checksums: true,
        wal_segment_size: rusty_wal::DEFAULT_SEGMENT_SIZE,
        encoding: rusty_catalog::ENCODING_UTF8,
        locale: "C".to_owned(),
        catalog_format_version: 1,
        feature_flags: vec!["data_checksums".to_owned()],
    }
}

fn write_cluster_metadata(dir: &Path, metadata: &ClusterMetadata) {
    fs::create_dir_all(dir.join("global")).expect("create global");
    write_metadata(&dir.join("global").join(METADATA_FILE), metadata).expect("write metadata");
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

#[test]
fn metadata_roundtrips_with_the_new_fields() {
    let metadata = sample_metadata(LayoutVersion::new(1, 0));
    let decoded = ClusterMetadata::decode(&metadata.encode()).expect("decode");
    assert_eq!(decoded, metadata);
    assert_eq!(decoded.layout, LayoutVersion::new(1, 0));
    assert_eq!(decoded.created_at, 1_700_000_000);
    assert_eq!(decoded.catalog_generation, 12);
    assert_eq!(decoded.feature_flags, vec!["data_checksums".to_owned()]);
}

#[test]
fn reading_an_older_or_newer_layout_reports_an_unsupported_version() {
    let temp = TempDir::new("layout");
    let dir = temp.data_dir();
    let path = dir.join("global").join(METADATA_FILE);
    for layout in [
        LayoutVersion::new(CLUSTER_LAYOUT_VERSION.major() + 1, 0),
        LayoutVersion::new(CLUSTER_LAYOUT_VERSION.major().saturating_sub(1), 0),
    ] {
        write_cluster_metadata(&dir, &sample_metadata(layout));
        let err = read_metadata(&path).expect_err("unsupported layout must fail");
        assert!(matches!(err, InitdbError::Metadata(_)));
        assert!(
            err.to_string()
                .contains("data directory was initialized by an unsupported version"),
            "unexpected message: {err}"
        );
    }
}

#[test]
fn metadata_format_version_is_checked() {
    let bytes = sample_metadata(CLUSTER_LAYOUT_VERSION).encode();
    let mut future = bytes.clone();
    future[8..12].copy_from_slice(&(METADATA_VERSION + 1).to_le_bytes());
    assert!(ClusterMetadata::decode(&future).is_err());
    let mut past = bytes;
    past[8..12].copy_from_slice(&(METADATA_VERSION - 1).to_le_bytes());
    let err = ClusterMetadata::decode(&past).expect_err("old format version");
    assert!(
        err.to_string()
            .contains("data directory was initialized by an unsupported version")
    );
}

#[test]
fn check_cluster_accepts_a_fresh_cluster() {
    let temp = TempDir::new("check_ok");
    let dir = temp.data_dir();
    let summary = initialize_ok(&Options::with_pgdata(&dir));
    let info = check_cluster(&dir).expect("fresh cluster is valid");
    assert_eq!(info.version, CLUSTER_FORMAT_VERSION);
    assert_eq!(info.layout, CLUSTER_LAYOUT_VERSION);
    assert_eq!(info.encoding, rusty_catalog::ENCODING_UTF8);
    assert_eq!(info.locale, "C");
    assert_eq!(info.system_identifier, summary.system_identifier);
    assert!(info.data_checksums);
}

#[test]
fn check_cluster_reports_a_bad_pg_version() {
    let temp = TempDir::new("check_version");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    fs::write(dir.join("PG_VERSION"), b"9.9\n").expect("write version");
    let err = check_cluster(&dir).expect_err("bad version");
    assert!(matches!(err, ClusterError::UnsupportedVersion { .. }));
    assert!(
        err.to_string()
            .contains("data directory was initialized by an unsupported version")
    );
}

#[test]
fn check_cluster_reports_a_missing_catalog_meta() {
    let temp = TempDir::new("check_catalog");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    fs::remove_file(dir.join("catalog.meta")).expect("remove catalog.meta");
    let err = check_cluster(&dir).expect_err("missing catalog.meta");
    assert!(matches!(err, ClusterError::MissingFile { .. }));
}

#[test]
fn check_cluster_reports_a_corrupt_catalog_meta() {
    let temp = TempDir::new("check_catalog_corrupt");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    fs::write(dir.join("catalog.meta"), b"not a catalog header").expect("corrupt catalog.meta");
    let err = check_cluster(&dir).expect_err("corrupt catalog.meta");
    assert!(matches!(err, ClusterError::InvalidCatalogMeta(_)));
}

#[test]
fn check_cluster_reports_a_system_identifier_mismatch() {
    let temp = TempDir::new("check_sysid");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    let mut metadata =
        read_metadata(&dir.join("global").join(METADATA_FILE)).expect("read metadata");
    metadata.system_identifier = metadata.system_identifier.wrapping_add(1);
    write_cluster_metadata(&dir, &metadata);
    let err = check_cluster(&dir).expect_err("system id mismatch");
    assert!(matches!(err, ClusterError::SystemIdentifierMismatch { .. }));
}

#[test]
fn check_cluster_reports_a_segment_size_mismatch() {
    let temp = TempDir::new("check_segment");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    let mut metadata =
        read_metadata(&dir.join("global").join(METADATA_FILE)).expect("read metadata");
    metadata.wal_segment_size *= 2;
    write_cluster_metadata(&dir, &metadata);
    let err = check_cluster(&dir).expect_err("segment size mismatch");
    assert!(matches!(err, ClusterError::SegmentSizeMismatch { .. }));
}

#[test]
fn check_cluster_reports_a_corrupt_control_file() {
    let temp = TempDir::new("check_control");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    fs::write(dir.join("global").join("pg_control"), b"garbage").expect("corrupt control file");
    let err = check_cluster(&dir).expect_err("corrupt control file");
    assert!(matches!(err, ClusterError::InvalidControlFile(_)));
}

#[test]
fn pg_controldata_matches_the_golden_output() {
    let temp = TempDir::new("controldata");
    let dir = temp.data_dir();
    fs::create_dir_all(dir.join("global")).expect("create global");
    let control = ControlFile::new(42, rusty_wal::DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
        .with_lsns(Lsn::ZERO, Lsn::ZERO)
        .with_state(ControlFileState::ShutDown);
    fs::write(
        dir.join("global").join("pg_control"),
        rusty_initdb::metadata::encode_control_file(&control, true),
    )
    .expect("write control file");
    write_cluster_metadata(&dir, &sample_metadata(CLUSTER_LAYOUT_VERSION));

    let output = Command::new(env!("CARGO_BIN_EXE_pg_controldata"))
        .arg("-D")
        .arg(&dir)
        .output()
        .expect("run pg_controldata");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = "\
pg_control version number:            1
Catalog version number:               1
Database cluster state:               shut down
Latest checkpoint location:           0/0
Latest checkpoint's REDO location:    0/0
Latest checkpoint's TimeLineID:       1
Database system identifier:           42
Data page checksum version:           1
Bytes per WAL segment:                16777216
";
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    // The library renders the same text.
    assert_eq!(
        ControlData::read(&dir).expect("read control data").format(),
        expected
    );
}

#[test]
fn upgrade_check_equal_layout_needs_no_upgrade() {
    let temp = TempDir::new("upgrade_equal");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    let check = check_upgrade(&dir, CLUSTER_LAYOUT_VERSION).expect("equal layout");
    assert_eq!(check.action, UpgradeAction::None);
    assert_eq!(check.data_layout, CLUSTER_LAYOUT_VERSION);
    assert_eq!(check.target_layout, CLUSTER_LAYOUT_VERSION);
}

#[test]
fn upgrade_check_older_layout_needs_pg_upgrade() {
    let temp = TempDir::new("upgrade_older");
    let dir = temp.data_dir();
    write_cluster_metadata(&dir, &sample_metadata(LayoutVersion::new(1, 0)));
    let check = check_upgrade(&dir, LayoutVersion::new(1, 1)).expect("older layout");
    assert_eq!(check.action, UpgradeAction::RunPgUpgrade);
    assert_eq!(check.data_layout, LayoutVersion::new(1, 0));
}

#[test]
fn upgrade_check_newer_layout_is_rejected() {
    let temp = TempDir::new("upgrade_newer");
    let dir = temp.data_dir();
    write_cluster_metadata(&dir, &sample_metadata(LayoutVersion::new(1, 2)));
    let err = check_upgrade(&dir, LayoutVersion::new(1, 1)).expect_err("newer layout");
    assert!(matches!(err, ClusterError::DataDirectoryNewer { .. }));
}

#[test]
fn upgrade_check_other_major_layout_is_rejected() {
    let temp = TempDir::new("upgrade_major");
    let dir = temp.data_dir();
    write_cluster_metadata(&dir, &sample_metadata(LayoutVersion::new(2, 0)));
    let err = check_upgrade(&dir, LayoutVersion::new(1, 0)).expect_err("other major");
    assert!(matches!(err, ClusterError::IncompatibleUpgrade { .. }));
    assert!(err.to_string().contains("same major layout"));
}

#[test]
fn wal_segment_size_option_is_recorded_and_creates_the_segment() {
    let temp = TempDir::new("wal_size");
    let dir = temp.data_dir();
    let mut options = Options::with_pgdata(&dir);
    options.wal_segment_size = 64 * 1024 * 1024;
    let summary = initialize_ok(&options);
    assert_eq!(summary.wal_segment_size, 64 * 1024 * 1024);
    let control = ControlFile::read(dir.join("global").join("pg_control")).expect("control");
    assert_eq!(control.wal_segment_size, 64 * 1024 * 1024);
    let metadata = read_metadata(&dir.join("global").join(METADATA_FILE)).expect("metadata");
    assert_eq!(metadata.wal_segment_size, 64 * 1024 * 1024);
    assert!(
        metadata
            .feature_flags
            .iter()
            .any(|flag| flag == "wal_segment_size")
    );
    let name = first_segment_name_for(64 * 1024 * 1024).expect("segment name");
    let segment = dir.join("pg_wal").join(name);
    assert_eq!(
        fs::metadata(segment).expect("segment").len(),
        64 * 1024 * 1024
    );
}

#[test]
fn wal_segment_sizes_are_validated() {
    for (mib, bytes) in [
        (1, 1024 * 1024),
        (16, 16 * 1024 * 1024),
        (1024, 1024 * 1024 * 1024),
    ] {
        assert_eq!(parse_wal_segment_size(&mib.to_string()).unwrap(), bytes);
    }
    for bad in ["0", "3", "2048", "-1", "abc", ""] {
        assert!(
            parse_wal_segment_size(bad).is_err(),
            "{bad} should be rejected"
        );
    }
}

#[cfg(unix)]
#[test]
fn allow_group_access_widens_permissions() {
    let temp = TempDir::new("group_access");
    let dir = temp.data_dir();
    let mut options = Options::with_pgdata(&dir);
    options.allow_group_access = true;
    initialize_ok(&options);
    assert_eq!(mode(&dir), 0o750);
    assert_eq!(mode(&dir.join("global")), 0o750);
    assert_eq!(mode(&dir.join("PG_VERSION")), 0o640);
    assert_eq!(mode(&dir.join("global").join("pg_control")), 0o640);
    let metadata = read_metadata(&dir.join("global").join(METADATA_FILE)).expect("metadata");
    assert!(
        metadata
            .feature_flags
            .iter()
            .any(|flag| flag == "group_access")
    );
}

#[cfg(unix)]
#[test]
fn default_permissions_stay_private() {
    let temp = TempDir::new("private");
    let dir = temp.data_dir();
    initialize_ok(&Options::with_pgdata(&dir));
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("PG_VERSION")), 0o600);
}
