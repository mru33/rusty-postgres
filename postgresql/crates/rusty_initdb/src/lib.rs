//! `initdb`: create and bootstrap a Rusty PostgreSQL data directory.
//!
//! The tool mirrors the responsibility of PostgreSQL's `initdb`: it creates
//! the cluster directory tree, writes the configuration and authentication
//! files, persists the control file and a catalog snapshot, and prints the
//! cluster identity so the server can be started afterwards.
//!
//! The on-disk format is Rusty PostgreSQL's own; it is not compatible with a
//! PostgreSQL installation. The layout nonetheless follows PostgreSQL's
//! naming so operators recognise `PGDATA`, `base/`, `global/`, `pg_wal/` and
//! the `pg_hba.conf`/`postgresql.conf` pair.
//!
//! * [`cli`] parses the command line and documents every option.
//! * [`layout`] creates the directory tree and enforces its permissions.
//! * [`metadata`] records bootstrap settings next to the catalog and control
//!   file.
//! * [`snapshot`] defines the catalog snapshot written to `global/`.
//! * [`config`] renders the generated configuration files.
//! * [`scram`] implements the SCRAM-SHA-256 verifier without external crates.
//! * [`wal`] writes the control file and the first WAL segment.
//! * [`cluster`] validates an existing data directory and checks upgrades.
//! * [`controldata`] renders the control file like `pg_controldata`.
//! * [`initialize`] ties those pieces together; [`run`] adds argument parsing.
//!
//! The `initdb` binary refuses to run as `root`. Library callers of
//! [`initialize`] are responsible for applying that policy themselves; see
//! [`check_running_user`].

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod checksums;
pub mod cli;
pub mod cluster;
pub mod config;
pub mod control;
pub mod controldata;
pub mod error;
pub mod init;
pub mod layout;
pub mod metadata;
pub mod resetwal;
pub mod scram;
pub mod snapshot;
pub mod tls;
pub mod wal;

pub use checksums::{
    BadPage, ChecksumAction, ChecksumReport, relation_files, run as run_checksums,
};
pub use cli::{
    AuthMethod, Command, Encoding, MAX_WAL_SEGMENT_MIB, MIN_WAL_SEGMENT_MIB, Options, SyncMethod,
    parse, parse_setting, parse_wal_segment_size,
};
pub use cluster::{
    ClusterError, ClusterInfo, UpgradeAction, UpgradeCheck, check_cluster, check_upgrade,
};
pub use config::{Locale, pg_hba_conf, pg_ident_conf, postgresql_auto_conf, postgresql_conf};
pub use control::{ClusterControl, control_crc, path_in as control_path, write_atomic};
pub use controldata::{ControlData, state_name};
pub use error::InitdbError;
pub use init::{
    CLUSTER_FORMAT_VERSION, INITDB_PARTIAL_MARKER, InitSummary, Outcome, check_running_user,
    initialize, run,
};
pub use layout::{
    CONFIG_FILES, DATA_DIR_MODE, DATA_DIRECTORIES, FILE_MODE, GROUP_DIR_MODE, GROUP_FILE_MODE,
    VERSION_FILE, create_data_directory, grant_group_access, resolve_data_directory, secure_tree,
    sync_tree, write_file_with_sync,
};
pub use metadata::{
    CLUSTER_LAYOUT_VERSION, CONTROL_EXTENSION_MAGIC, CONTROL_EXTENSION_OFFSET,
    CONTROL_EXTENSION_VERSION, ClusterMetadata, KNOWN_FEATURE_FLAGS, LayoutVersion, METADATA_FILE,
    METADATA_MAGIC, METADATA_VERSION, control_file_data_checksums, read_metadata, write_metadata,
    write_metadata_with_sync,
};
pub use resetwal::{ResetOptions, ResetOutcome, parse_wal_file, reset as reset_wal};
pub use scram::{
    SCRAM_ITERATIONS, SCRAM_MECHANISM, base64_encode, generate_verifier, hmac_sha256,
    pbkdf2_hmac_sha256, random_salt, sha256,
};
pub use snapshot::{
    CATALOG_FORMAT_VERSION, CatalogSnapshot, CredentialRecord, DatabaseRecord, NamespaceRecord,
    RoleRecord, SNAPSHOT_FILE, SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC, read_snapshot,
    write_snapshot, write_snapshot_with_sync,
};
pub use tls::{SERVER_CERT_FILE, SERVER_KEY_FILE, ensure_tls_certificate};
pub use wal::{CONTROL_FILE_NAME, WalBootstrap, first_segment_name, first_segment_name_for};
