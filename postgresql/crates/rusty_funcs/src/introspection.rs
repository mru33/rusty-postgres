//! Server introspection helper functions: configuration, control file,
//! timezone listings, prepared statements, GUC settings, ACL explosion and
//! WAL file-name helpers.
//!
//! The registry has no row-returning function protocol, so functions that
//! return a PostgreSQL record return a `text[]` whose elements are the
//! PostgreSQL composite text format `(field1,field2,...)` of each row. The
//! corresponding commonly queried information is also exposed as virtual
//! relations by the server.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::datetime::{Interval, TimestampTz};
use rusty_types::oid::{
    OID_BOOL, OID_INT4, OID_INT8, OID_OID, OID_TEXT, OID_XID8,
};
use rusty_types::timezone::{DEFAULT_ZONEINFO_ROOT, TimeZoneDatabase, TzifZone};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::privilege::parse_acl_item;
use crate::registry::Registry;
use crate::session_context::{SettingDetail, session_context};
use crate::snapshot::parse_snapshot;
use crate::wal::WAL_SEGMENT_SIZE;

/// Seconds between the Unix epoch and the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;

/// Size of the serialized control file.
const CONTROL_FILE_SIZE: usize = 64;

/// Magic value at the start of `global/pg_control`.
const CONTROL_FILE_MAGIC: u32 = 0x5250_4743;

/// Size of `XLogId` space in bytes.
const LOG_SPACE: u64 = 0x1_0000_0000;

const ARG_NONE: &[u32] = &[];
const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_TEXT_ARRAY: &[u32] = &[OID_TEXT_ARRAY];
const ARG_OID_INTS: &[u32] = &[OID_OID, OID_OID, OID_INT4];

/// One `(name, setting)` entry of `pg_config` / `pg_config()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigEntry {
    /// Configuration parameter name.
    pub name: String,
    /// Configuration parameter value.
    pub setting: String,
}

/// Fields returned by `pg_control_system()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlSystemInfo {
    /// Control file format version.
    pub pg_control_version: i32,
    /// Catalog definitions version.
    pub catalog_version_no: i32,
    /// Cluster system identifier.
    pub system_identifier: u64,
    /// Last modification time of the control file.
    pub last_modified: i64,
}

/// Fields returned by `pg_control_checkpoint()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlCheckpointInfo {
    /// Last completed checkpoint LSN.
    pub checkpoint_lsn: u64,
    /// Redo LSN of the last checkpoint.
    pub redo_lsn: u64,
    /// WAL file holding the redo location.
    pub redo_wal_file: String,
    /// Timeline of the last checkpoint.
    pub timeline_id: i32,
    /// Previous timeline of the last checkpoint.
    pub prev_timeline_id: i32,
    /// Whether full page writes were enabled at the checkpoint.
    pub full_page_writes: bool,
    /// Next transaction id as `epoch:xid`.
    pub next_xid: String,
    /// Next OID.
    pub next_oid: u32,
    /// Next multixact id.
    pub next_multixact_id: u32,
    /// Next multixact offset.
    pub next_multi_offset: u32,
    /// Oldest transaction id.
    pub oldest_xid: u32,
    /// Database of the oldest transaction id.
    pub oldest_xid_dbid: u32,
    /// Oldest active transaction id.
    pub oldest_active_xid: u32,
    /// Oldest multixact id.
    pub oldest_multi_xid: u32,
    /// Database of the oldest multixact.
    pub oldest_multi_dbid: u32,
    /// Oldest commit timestamp transaction id.
    pub oldest_commit_ts_xid: u32,
    /// Newest commit timestamp transaction id.
    pub newest_commit_ts_xid: u32,
    /// Checkpoint time.
    pub checkpoint_time: i64,
}

/// Fields returned by `pg_control_recovery()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRecoveryInfo {
    /// Minimum recovery end LSN.
    pub min_recovery_end_lsn: u64,
    /// Minimum recovery end timeline.
    pub min_recovery_end_timeline: i32,
    /// Backup start LSN.
    pub backup_start_lsn: u64,
    /// Backup end LSN.
    pub backup_end_lsn: u64,
    /// Whether the end of backup record is required.
    pub end_of_backup_record_required: bool,
}

/// Fields returned by `pg_control_init()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlInitInfo {
    /// Maximum data alignment.
    pub max_data_alignment: i32,
    /// Database block size.
    pub database_block_size: i32,
    /// Blocks per segment.
    pub blocks_per_segment: i32,
    /// WAL block size.
    pub wal_block_size: i32,
    /// Bytes per WAL segment.
    pub bytes_per_wal_segment: i32,
    /// Maximum identifier length.
    pub max_identifier_length: i32,
    /// Maximum number of index columns.
    pub max_index_columns: i32,
    /// Maximum TOAST chunk size.
    pub max_toast_chunk_size: i32,
    /// Large object chunk size.
    pub large_object_chunk_size: i32,
    /// Whether float8 is passed by value.
    pub float8_pass_by_value: bool,
    /// Data page checksum version.
    pub data_page_checksum_version: i32,
    /// Default char signedness.
    pub default_char_signedness: bool,
}

/// The file metadata returned by `pg_stat_file()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStat {
    /// File size in bytes.
    pub size: i64,
    /// Last access time as Unix seconds.
    pub access: i64,
    /// Last modification time as Unix seconds.
    pub modification: i64,
    /// Last status change time as Unix seconds, when available.
    pub change: Option<i64>,
    /// Creation time as Unix seconds, when available.
    pub creation: Option<i64>,
    /// Whether the path is a directory.
    pub isdir: bool,
}

/// One row of `pg_timezone_names` / `pg_timezone_names()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimezoneName {
    /// Time zone name.
    pub name: String,
    /// Current abbreviation.
    pub abbrev: String,
    /// Current UTC offset in seconds.
    pub utc_offset: i32,
    /// Whether daylight saving time is currently in effect.
    pub is_dst: bool,
}

/// One row of `pg_timezone_abbrevs` / `pg_timezone_abbrevs()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimezoneAbbrev {
    /// Time zone abbreviation.
    pub abbrev: String,
    /// UTC offset in seconds.
    pub utc_offset: i32,
    /// Whether this is a daylight-savings abbreviation.
    pub is_dst: bool,
}

/// One row of `aclexplode()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AclExplodedItem {
    /// Grantor role OID as text.
    pub grantor: String,
    /// Grantee role OID as text (`0` for PUBLIC).
    pub grantee: String,
    /// Single privilege keyword such as `SELECT`.
    pub privilege_type: String,
    /// Whether the privilege is grantable onward.
    pub is_grantable: bool,
}

/// Registers the introspection helper functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for (name, args, ret, volatility, function) in [
        (
            "pg_config",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            pg_config as ScalarFn,
        ),
        (
            "pg_control_system",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_control_system,
        ),
        (
            "pg_control_checkpoint",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_control_checkpoint,
        ),
        (
            "pg_control_recovery",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_control_recovery,
        ),
        (
            "pg_control_init",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_control_init,
        ),
        (
            "pg_split_walfile_name",
            ARG_TEXT,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            pg_split_walfile_name,
        ),
        (
            "pg_walfile_name_offset",
            &[rusty_types::oid::OID_PG_LSN],
            OID_TEXT_ARRAY,
            Volatility::Immutable,
            pg_walfile_name_offset,
        ),
        (
            "pg_options_to_table",
            ARG_TEXT_ARRAY,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            pg_options_to_table,
        ),
        (
            "pg_visible_in_snapshot",
            &[OID_XID8, OID_TEXT],
            OID_BOOL,
            Volatility::Immutable,
            pg_visible_in_snapshot_xid8,
        ),
        (
            "pg_visible_in_snapshot",
            &[OID_INT8, OID_TEXT],
            OID_BOOL,
            Volatility::Immutable,
            pg_visible_in_snapshot,
        ),
        (
            "pg_show_all_settings",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_show_all_settings,
        ),
        (
            "pg_prepared_statement",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_prepared_statement,
        ),
        (
            "pg_timezone_names",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_timezone_names,
        ),
        (
            "pg_timezone_abbrevs",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_timezone_abbrevs,
        ),
        (
            "pg_timezone_abbrevs_abbrevs",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_timezone_abbrevs_abbrevs,
        ),
        (
            "pg_timezone_abbrevs_zone",
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_timezone_abbrevs_zone,
        ),
        (
            "aclexplode",
            ARG_TEXT_ARRAY,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            aclexplode,
        ),
        (
            "pg_get_acl",
            ARG_OID_INTS,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            pg_get_acl,
        ),
    ] {
        register_function(registry, name, args, ret, volatility, function)?;
    }
    Ok(())
}

/// Registers one strict scalar function with an explicit volatility.
fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    volatility: Volatility,
    function: ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        volatility,
        true,
        Implementation::Scalar(function),
    )?;
    Ok(())
}

/// Formats one row in PostgreSQL composite text format.
pub(crate) fn composite_row(fields: &[Datum]) -> Datum {
    Datum::Text(rusty_types::composite::format(fields))
}

/// Builds a text array from composite row elements.
fn row_array(rows: Vec<Datum>) -> Datum {
    Datum::Array(rows)
}

/// Returns the current Unix time in seconds.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Converts Unix seconds into a `timestamptz` datum.
pub fn timestamp_from_unix(seconds: i64) -> TimestampTz {
    TimestampTz::from_micros(
        seconds
            .saturating_sub(POSTGRES_EPOCH_UNIX_SECONDS)
            .saturating_mul(1_000_000),
    )
}

/// Formats an interval offset in seconds as a datum.
pub fn interval_from_offset(seconds: i32) -> Interval {
    Interval::new(0, 0, i64::from(seconds).saturating_mul(1_000_000))
}

/// Formats an I/O error without Rust's trailing `(os error N)` suffix.
fn io_message(error: &std::io::Error) -> String {
    let message = error.to_string();
    match message.find(" (os error ") {
        Some(index) => message[..index].to_owned(),
        None => message,
    }
}

// -- pg_config ---------------------------------------------------------------

/// Returns the entries of `pg_config` / `pg_config()` derived from the running
/// executable and build.
pub fn server_config_entries() -> Vec<ConfigEntry> {
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("postgres"));
    let bindir = executable
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let prefix = bindir.parent().unwrap_or(&bindir).to_path_buf();
    let sharedir = [
        prefix.join("share").join("postgresql"),
        prefix.join("share"),
    ]
    .into_iter()
    .find(|path| path.is_dir())
    .unwrap_or_else(|| bindir.clone());
    let libdir = prefix.join("lib");
    let libdir = if libdir.is_dir() { libdir } else { bindir.clone() };
    let pkglibdir = prefix.join("lib").join("postgresql");
    let pkglibdir = if pkglibdir.is_dir() {
        pkglibdir
    } else {
        libdir.clone()
    };
    let docdir = prefix.join("share").join("doc").join("postgresql");
    let docdir = if docdir.is_dir() {
        docdir
    } else {
        sharedir.clone()
    };
    let includedir = prefix.join("include").join("postgresql");
    let includedir = if includedir.is_dir() {
        includedir
    } else {
        bindir.clone()
    };
    let includedir_server = includedir.join("server");
    let includedir_server = if includedir_server.is_dir() {
        includedir_server
    } else {
        includedir.clone()
    };
    let localedir = prefix.join("share").join("locale");
    let localedir = if localedir.is_dir() {
        localedir
    } else {
        sharedir.clone()
    };
    let mandir = prefix.join("share").join("man");
    let mandir = if mandir.is_dir() {
        mandir
    } else {
        sharedir.clone()
    };
    let sysconfdir = prefix.join("etc");
    let sysconfdir = if sysconfdir.is_dir() {
        sysconfdir
    } else {
        bindir.clone()
    };
    let pgxs = pkglibdir
        .join("pgxs")
        .join("src")
        .join("makefiles")
        .join("pgxs.mk");
    let version = format!(
        "PostgreSQL 18.0 (Rusty PostgreSQL {})",
        env!("CARGO_PKG_VERSION")
    );

    let entries = [
        ("BINDIR", bindir.to_string_lossy().into_owned()),
        ("DOCDIR", docdir.to_string_lossy().into_owned()),
        ("HTMLDIR", docdir.to_string_lossy().into_owned()),
        ("INCLUDEDIR", includedir.to_string_lossy().into_owned()),
        ("PKGINCLUDEDIR", includedir.to_string_lossy().into_owned()),
        (
            "INCLUDEDIR-SERVER",
            includedir_server.to_string_lossy().into_owned(),
        ),
        ("LIBDIR", libdir.to_string_lossy().into_owned()),
        ("PKGLIBDIR", pkglibdir.to_string_lossy().into_owned()),
        ("LOCALEDIR", localedir.to_string_lossy().into_owned()),
        ("MANDIR", mandir.to_string_lossy().into_owned()),
        ("SHAREDIR", sharedir.to_string_lossy().into_owned()),
        ("SYSCONFDIR", sysconfdir.to_string_lossy().into_owned()),
        ("PGXS", pgxs.to_string_lossy().into_owned()),
        ("CONFIGURE", "not recorded".to_owned()),
        ("CC", option_env!("CC").unwrap_or("not recorded").to_owned()),
        ("CPPFLAGS", "not recorded".to_owned()),
        ("CFLAGS", "not recorded".to_owned()),
        ("CFLAGS_SL", "not recorded".to_owned()),
        ("LDFLAGS", "not recorded".to_owned()),
        ("LDFLAGS_EX", "not recorded".to_owned()),
        ("LDFLAGS_SL", "not recorded".to_owned()),
        ("LIBS", "not recorded".to_owned()),
        ("VERSION", version),
    ];
    entries
        .into_iter()
        .map(|(name, setting)| ConfigEntry {
            name: name.to_owned(),
            setting,
        })
        .collect()
}

/// `pg_config()`.
fn pg_config(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = server_config_entries()
        .into_iter()
        .map(|entry| {
            composite_row(&[
                Datum::Text(entry.name),
                Datum::Text(entry.setting),
            ])
        })
        .collect();
    Ok(row_array(rows))
}

// -- Control file functions -------------------------------------------------

/// Raw fields read from `global/pg_control` and its companion metadata.
struct RawControl {
    pg_control_version: u32,
    catalog_version_no: u32,
    system_identifier: u64,
    checkpoint_lsn: u64,
    redo_lsn: u64,
    timeline: u32,
    wal_segment_size: u64,
    #[allow(dead_code)]
    state: u8,
    data_checksums: bool,
    modified: i64,
    next_xid: u32,
}

/// Locates `global/pg_control` relative to the session data directory.
fn control_file_path() -> PathBuf {
    match crate::session_context::data_directory() {
        Some(directory) => Path::new(&directory).join("global").join("pg_control"),
        None => Path::new("global").join("pg_control"),
    }
}

/// Parses `global/cluster.meta`, returning `(catalog version, data checksums)`.
fn read_cluster_metadata(data_dir: Option<&Path>) -> Option<(u32, bool)> {
    let directory = data_dir?;
    let bytes = fs::read(directory.join("global").join("cluster.meta")).ok()?;
    if bytes.len() < 57 || &bytes[0..8] != b"RYINITM1" {
        return None;
    }
    let data_checksums = bytes[40] != 0;
    let locale_len =
        u32::from_le_bytes(bytes[53..57].try_into().ok()?) as usize;
    let position = 57usize.checked_add(locale_len)?;
    let end = position.checked_add(4)?;
    let catalog_version =
        u32::from_le_bytes(bytes.get(position..end)?.try_into().ok()?);
    Some((catalog_version, data_checksums))
}

/// Reads the WAL segment size from `global/pg_control`, falling back to the
/// default 16 MiB.
fn wal_segment_size() -> u64 {
    if let Ok(raw) = read_control_file()
        && raw.wal_segment_size > 0
        && LOG_SPACE % raw.wal_segment_size == 0
    {
        return raw.wal_segment_size;
    }
    WAL_SEGMENT_SIZE
}

/// Reads and decodes the control file.
fn read_control_file() -> Result<RawControl, FuncError> {
    let path = control_file_path();
    let display = path.to_string_lossy().into_owned();
    let bytes = fs::read(&path).map_err(|error| {
        FuncError::UndefinedFile(format!(
            "could not open file \"{display}\" for reading: {}",
            io_message(&error)
        ))
    })?;
    if bytes.len() < CONTROL_FILE_SIZE
        || u32::from_le_bytes(bytes[0..4].try_into().expect("four-byte slice"))
            != CONTROL_FILE_MAGIC
    {
        return Err(FuncError::Runtime {
            sqlstate: "XX001",
            message: format!("invalid control file \"{display}\""),
        });
    }
    let read_u32 = |start: usize| -> u32 {
        u32::from_le_bytes(bytes[start..start + 4].try_into().expect("four-byte slice"))
    };
    let read_u64 = |start: usize| -> u64 {
        u64::from_le_bytes(bytes[start..start + 8].try_into().expect("eight-byte slice"))
    };
    let data_dir = crate::session_context::data_directory().map(PathBuf::from);
    let metadata = read_cluster_metadata(data_dir.as_deref());
    let extension_checksums = if bytes.len() >= 50 && &bytes[45..48] == b"RID" {
        Some(bytes[49] != 0)
    } else {
        None
    };
    let data_checksums = extension_checksums
        .or_else(|| metadata.map(|(_, checksums)| checksums))
        .unwrap_or(false);
    let catalog_version_no = metadata.map(|(version, _)| version).unwrap_or(1);
    let modified = fs::metadata(&path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or_else(unix_now);
    let next_xid = data_dir
        .as_deref()
        .and_then(|dir| fs::read_to_string(dir.join("global").join("next_xid")).ok())
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(3);
    Ok(RawControl {
        pg_control_version: read_u32(4),
        catalog_version_no,
        system_identifier: read_u64(8),
        checkpoint_lsn: read_u64(16),
        redo_lsn: read_u64(24),
        timeline: read_u32(32),
        wal_segment_size: read_u64(36),
        state: bytes[44],
        data_checksums,
        modified,
        next_xid,
    })
}

/// Formats a WAL segment file name for a segment number, timeline and
/// segment size.
pub fn wal_file_name_for(segment: u64, timeline: u32, segment_size: u64) -> String {
    let size = if segment_size == 0 {
        WAL_SEGMENT_SIZE
    } else {
        segment_size
    };
    let per_log = LOG_SPACE / size;
    let log = segment / per_log.max(1);
    let seg = segment % per_log.max(1);
    format!("{timeline:08X}{log:08X}{seg:08X}")
}

/// Reads the control file helpers shared by the `pg_control_*` functions.
fn control_system_info() -> Result<ControlSystemInfo, FuncError> {
    let raw = read_control_file()?;
    Ok(ControlSystemInfo {
        pg_control_version: i32::try_from(raw.pg_control_version).unwrap_or(i32::MAX),
        catalog_version_no: i32::try_from(raw.catalog_version_no).unwrap_or(i32::MAX),
        system_identifier: raw.system_identifier,
        last_modified: raw.modified,
    })
}

/// Reads the checkpoint fields returned by `pg_control_checkpoint()`.
pub fn control_checkpoint_info() -> Result<ControlCheckpointInfo, FuncError> {
    let raw = read_control_file()?;
    let segment_size = if raw.wal_segment_size > 0 {
        raw.wal_segment_size
    } else {
        WAL_SEGMENT_SIZE
    };
    let redo_segment = raw.redo_lsn / segment_size;
    Ok(ControlCheckpointInfo {
        checkpoint_lsn: raw.checkpoint_lsn,
        redo_lsn: raw.redo_lsn,
        redo_wal_file: wal_file_name_for(redo_segment, raw.timeline, segment_size),
        timeline_id: i32::try_from(raw.timeline).unwrap_or(i32::MAX),
        prev_timeline_id: 0,
        full_page_writes: true,
        next_xid: format!("0:{}", raw.next_xid),
        next_oid: 16384,
        next_multixact_id: 1,
        next_multi_offset: 0,
        oldest_xid: 3,
        oldest_xid_dbid: 1,
        oldest_active_xid: 3,
        oldest_multi_xid: 1,
        oldest_multi_dbid: 1,
        oldest_commit_ts_xid: 0,
        newest_commit_ts_xid: 0,
        checkpoint_time: raw.modified,
    })
}

/// Reads the recovery fields returned by `pg_control_recovery()`.
pub fn control_recovery_info() -> Result<ControlRecoveryInfo, FuncError> {
    let raw = read_control_file()?;
    Ok(ControlRecoveryInfo {
        min_recovery_end_lsn: 0,
        min_recovery_end_timeline: i32::try_from(raw.timeline).unwrap_or(i32::MAX),
        backup_start_lsn: 0,
        backup_end_lsn: 0,
        end_of_backup_record_required: false,
    })
}

/// Reads the initialization fields returned by `pg_control_init()`.
pub fn control_init_info() -> Result<ControlInitInfo, FuncError> {
    let raw = read_control_file()?;
    let block_size = session_context()
        .and_then(|context| context.setting("block_size").and_then(|value| value.parse::<i32>().ok()))
        .unwrap_or(8192);
    let segment_size = if raw.wal_segment_size > 0 {
        raw.wal_segment_size
    } else {
        WAL_SEGMENT_SIZE
    };
    Ok(ControlInitInfo {
        max_data_alignment: i32::try_from(std::mem::align_of::<u64>()).unwrap_or(8),
        database_block_size: block_size,
        blocks_per_segment: 0x4000_0000 / block_size.max(1),
        wal_block_size: 8192,
        bytes_per_wal_segment: i32::try_from(segment_size).unwrap_or(i32::MAX),
        max_identifier_length: 63,
        max_index_columns: 32,
        max_toast_chunk_size: 1996,
        large_object_chunk_size: 2048,
        float8_pass_by_value: cfg!(target_pointer_width = "64"),
        data_page_checksum_version: i32::from(raw.data_checksums),
        default_char_signedness: cfg!(not(target_arch = "aarch64")),
    })
}

/// `pg_control_system()`.
fn pg_control_system(_: &[Datum]) -> Result<Datum, FuncError> {
    let info = control_system_info()?;
    Ok(row_array(vec![composite_row(&[
        Datum::Int4(info.pg_control_version),
        Datum::Int4(info.catalog_version_no),
        Datum::Text(info.system_identifier.to_string()),
        Datum::TimestampTz(timestamp_from_unix(info.last_modified)),
    ])]))
}

/// `pg_control_checkpoint()`.
fn pg_control_checkpoint(_: &[Datum]) -> Result<Datum, FuncError> {
    let info = control_checkpoint_info()?;
    Ok(row_array(vec![composite_row(&[
        Datum::PgLsn(PgLsn(info.checkpoint_lsn)),
        Datum::PgLsn(PgLsn(info.redo_lsn)),
        Datum::Text(info.redo_wal_file),
        Datum::Int4(info.timeline_id),
        Datum::Int4(info.prev_timeline_id),
        Datum::Bool(info.full_page_writes),
        Datum::Text(info.next_xid),
        Datum::Oid(info.next_oid),
        Datum::Oid(info.next_multixact_id),
        Datum::Oid(info.next_multi_offset),
        Datum::Oid(info.oldest_xid),
        Datum::Oid(info.oldest_xid_dbid),
        Datum::Oid(info.oldest_active_xid),
        Datum::Oid(info.oldest_multi_xid),
        Datum::Oid(info.oldest_multi_dbid),
        Datum::Oid(info.oldest_commit_ts_xid),
        Datum::Oid(info.newest_commit_ts_xid),
        Datum::TimestampTz(timestamp_from_unix(info.checkpoint_time)),
    ])]))
}

/// `pg_control_recovery()`.
fn pg_control_recovery(_: &[Datum]) -> Result<Datum, FuncError> {
    let info = control_recovery_info()?;
    Ok(row_array(vec![composite_row(&[
        Datum::PgLsn(PgLsn(info.min_recovery_end_lsn)),
        Datum::Int4(info.min_recovery_end_timeline),
        Datum::PgLsn(PgLsn(info.backup_start_lsn)),
        Datum::PgLsn(PgLsn(info.backup_end_lsn)),
        Datum::Bool(info.end_of_backup_record_required),
    ])]))
}

/// `pg_control_init()`.
fn pg_control_init(_: &[Datum]) -> Result<Datum, FuncError> {
    let info = control_init_info()?;
    Ok(row_array(vec![composite_row(&[
        Datum::Int4(info.max_data_alignment),
        Datum::Int4(info.database_block_size),
        Datum::Int4(info.blocks_per_segment),
        Datum::Int4(info.wal_block_size),
        Datum::Int4(info.bytes_per_wal_segment),
        Datum::Int4(info.max_identifier_length),
        Datum::Int4(info.max_index_columns),
        Datum::Int4(info.max_toast_chunk_size),
        Datum::Int4(info.large_object_chunk_size),
        Datum::Bool(info.float8_pass_by_value),
        Datum::Int4(info.data_page_checksum_version),
        Datum::Bool(info.default_char_signedness),
    ])]))
}

// -- File stat ---------------------------------------------------------------

/// Resolves a file name against the cluster data directory when relative.
pub fn resolve_path(name: &str) -> PathBuf {
    let path = Path::new(name);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match crate::session_context::data_directory() {
        Some(directory) => Path::new(&directory).join(path),
        None => path.to_path_buf(),
    }
}

/// Stats a file, returning `None` when it is missing and `missing_ok` is true.
pub fn stat_file(name: &str, missing_ok: bool) -> Result<Option<FileStat>, FuncError> {
    let path = resolve_path(name);
    let display = path.to_string_lossy().into_owned();
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && missing_ok => {
            return Ok(None);
        }
        Err(error) => {
            return Err(FuncError::UndefinedFile(format!(
                "could not stat file \"{display}\": {}",
                io_message(&error)
            )));
        }
    };
    let seconds = |time: Result<SystemTime, std::io::Error>| -> Option<i64> {
        time.ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
    };
    let access = seconds(metadata.accessed()).unwrap_or(0);
    let modification = seconds(metadata.modified()).unwrap_or(0);
    #[cfg(unix)]
    let (change, creation) = {
        use std::os::unix::fs::MetadataExt;
        (Some(metadata.ctime()), None)
    };
    #[cfg(not(unix))]
    let (change, creation) = {
        let created = seconds(metadata.created());
        (None, created)
    };
    Ok(Some(FileStat {
        size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
        access,
        modification,
        change,
        creation,
        isdir: metadata.is_dir(),
    }))
}

// -- WAL file name helpers --------------------------------------------------

/// Parses a 24-hex-digit WAL file name into `(segment_number, timeline_id)`.
pub fn split_walfile_name(
    file_name: &str,
    segment_size: u64,
) -> Result<(u64, u32), FuncError> {
    let upper = file_name.to_ascii_uppercase();
    if upper.len() != 24 || !upper.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(FuncError::InvalidArgument(format!(
            "invalid WAL file name \"{file_name}\""
        )));
    }
    let timeline = u32::from_str_radix(&upper[0..8], 16)
        .map_err(|_| invalid_wal_file_name(file_name))?;
    let log = u32::from_str_radix(&upper[8..16], 16)
        .map_err(|_| invalid_wal_file_name(file_name))?;
    let seg = u32::from_str_radix(&upper[16..24], 16)
        .map_err(|_| invalid_wal_file_name(file_name))?;
    let size = if segment_size == 0 {
        WAL_SEGMENT_SIZE
    } else {
        segment_size
    };
    let per_log = LOG_SPACE / size;
    let segment = u64::from(log)
        .checked_mul(per_log)
        .and_then(|value| value.checked_add(u64::from(seg)))
        .ok_or_else(|| invalid_wal_file_name(file_name))?;
    Ok((segment, timeline))
}

/// Builds PostgreSQL's invalid WAL file name error.
fn invalid_wal_file_name(file_name: &str) -> FuncError {
    FuncError::InvalidArgument(format!("invalid WAL file name \"{file_name}\""))
}

/// `pg_split_walfile_name(text)`.
fn pg_split_walfile_name(args: &[Datum]) -> Result<Datum, FuncError> {
    let file_name = text_arg(args, 0)?;
    let (segment, timeline) = split_walfile_name(file_name, wal_segment_size())?;
    Ok(row_array(vec![composite_row(&[
        Datum::Numeric(
            rusty_types::numeric::Numeric::parse(&segment.to_string())
                .map_err(|error| FuncError::InvalidArgument(error.to_string()))?,
        ),
        Datum::Int8(i64::from(timeline)),
    ])]))
}

/// `pg_walfile_name_offset(pg_lsn)`.
fn pg_walfile_name_offset(args: &[Datum]) -> Result<Datum, FuncError> {
    let lsn = lsn_arg(args, 0)?;
    let (segment_size, timeline) = match read_control_file() {
        Ok(raw) if raw.wal_segment_size > 0 && LOG_SPACE % raw.wal_segment_size == 0 => {
            (raw.wal_segment_size, raw.timeline)
        }
        _ => (WAL_SEGMENT_SIZE, 1),
    };
    let segment = lsn.0 / segment_size;
    let offset = lsn.0 % segment_size;
    let file_name = wal_file_name_for(segment, timeline, segment_size);
    Ok(row_array(vec![composite_row(&[
        Datum::Text(file_name),
        Datum::Int4(i32::try_from(offset).unwrap_or(i32::MAX)),
    ])]))
}

/// Extracts a `pg_lsn` argument.
fn lsn_arg(args: &[Datum], index: usize) -> Result<PgLsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(*value),
        Some(Datum::Text(value)) => PgLsn::parse(value).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type pg_lsn: \"{value}\""
            ))
        }),
        other => Err(wrong_type("pg_lsn", other)),
    }
}

// -- pg_options_to_table ----------------------------------------------------

/// Parses an options array into `(name, value)` pairs.
pub fn options_to_table(options: &[String]) -> Vec<(String, Option<String>)> {
    options
        .iter()
        .map(|option| match option.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (option.clone(), None),
        })
        .collect()
}

/// `pg_options_to_table(text[])`.
fn pg_options_to_table(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = text_array_arg(args, 0)?;
    let rows = options_to_table(&items)
        .into_iter()
        .map(|(name, value)| {
            composite_row(&[
                Datum::Text(name),
                value.map_or(Datum::Null, Datum::Text),
            ])
        })
        .collect();
    Ok(row_array(rows))
}

// -- pg_visible_in_snapshot -------------------------------------------------

/// Evaluates `pg_visible_in_snapshot`: versions below `xmin` are visible,
/// versions at or above `xmax` are not, in-progress versions are not, and
/// everything else is visible.
pub fn visible_in_snapshot(xid: u64, snapshot: &str) -> Result<bool, FuncError> {
    let parsed = parse_snapshot(snapshot)
        .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?;
    if xid < u64::from(parsed.xmin) {
        return Ok(true);
    }
    if xid >= u64::from(parsed.xmax) {
        return Ok(false);
    }
    Ok(!parsed.xip.iter().any(|entry| u64::from(*entry) == xid))
}

/// Extracts a non-negative xid from an xid8 or bigint datum.
fn xid_arg(args: &[Datum], index: usize) -> Result<u64, FuncError> {
    match args.get(index) {
        Some(Datum::Xid8(value)) => Ok(value.0),
        Some(Datum::Int8(value)) => u64::try_from(*value).map_err(|_| {
            FuncError::InvalidArgument("transaction ID must not be negative".to_owned())
        }),
        Some(Datum::Int4(value)) => u64::try_from(*value).map_err(|_| {
            FuncError::InvalidArgument("transaction ID must not be negative".to_owned())
        }),
        Some(Datum::Int2(value)) => u64::try_from(*value).map_err(|_| {
            FuncError::InvalidArgument("transaction ID must not be negative".to_owned())
        }),
        other => Err(wrong_type("xid8", other)),
    }
}

/// `pg_visible_in_snapshot(xid8, pg_snapshot)`.
fn pg_visible_in_snapshot_xid8(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = match args.first() {
        Some(Datum::Xid8(value)) => value.0,
        other => return Err(wrong_type("xid8", other)),
    };
    let snapshot = text_arg(args, 1)?;
    Ok(Datum::Bool(visible_in_snapshot(xid, snapshot)?))
}

/// `pg_visible_in_snapshot(bigint, pg_snapshot)` fallback signature.
fn pg_visible_in_snapshot(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = xid_arg(args, 0)?;
    let snapshot = text_arg(args, 1)?;
    Ok(Datum::Bool(visible_in_snapshot(xid, snapshot)?))
}

// -- Settings and prepared statements --------------------------------------

/// Default setting details used when no server session is installed.
fn default_setting_details() -> Vec<SettingDetail> {
    let mut details = Vec::new();
    if let Some(context) = session_context() {
        if !context.setting_details.is_empty() {
            return context.setting_details;
        }
        for (name, value) in context.settings {
            details.push(SettingDetail {
                name,
                setting: value,
                boot_val: None,
                reset_val: None,
                ..SettingDetail::default()
            });
        }
    }
    details.sort_by(|left, right| left.name.cmp(&right.name));
    details
}

/// Returns the current session's setting details for views and functions.
pub fn session_setting_details() -> Vec<SettingDetail> {
    default_setting_details()
}

/// Converts one setting detail into a 17-field composite row.
pub fn setting_detail_row(detail: &SettingDetail) -> Datum {
    composite_row(&[
        Datum::Text(detail.name.clone()),
        Datum::Text(detail.setting.clone()),
        optional_text(&detail.unit),
        optional_text(&detail.category),
        optional_text(&detail.short_desc),
        optional_text(&detail.extra_desc),
        optional_text(&detail.context),
        optional_text(&detail.vartype),
        optional_text(&detail.source),
        optional_text(&detail.min_val),
        optional_text(&detail.max_val),
        detail.enumvals.as_ref().map_or(Datum::Null, |values| {
            Datum::Array(values.iter().cloned().map(Datum::Text).collect())
        }),
        optional_text(&detail.boot_val),
        optional_text(&detail.reset_val),
        optional_text(&detail.sourcefile),
        detail
            .sourceline
            .map_or(Datum::Null, |line| Datum::Int4(line)),
        Datum::Bool(detail.pending_restart),
    ])
}

/// Converts an optional string to a text datum or NULL.
fn optional_text(value: &Option<String>) -> Datum {
    value
        .as_ref()
        .map_or(Datum::Null, |text| Datum::Text(text.clone()))
}

/// `pg_show_all_settings()`.
fn pg_show_all_settings(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = default_setting_details()
        .iter()
        .map(setting_detail_row)
        .collect();
    Ok(row_array(rows))
}

/// Converts one prepared statement entry into a composite row.
pub fn prepared_statement_row(entry: &crate::PreparedStatementInfo) -> Datum {
    composite_row(&[
        Datum::Text(entry.name.clone()),
        Datum::Text(entry.statement.clone()),
        Datum::TimestampTz(timestamp_from_unix(i64::try_from(entry.prepare_time).unwrap_or(0))),
        Datum::Array(
            entry
                .parameter_types
                .iter()
                .cloned()
                .map(Datum::Text)
                .collect(),
        ),
        entry.result_types.as_ref().map_or(Datum::Null, |types| {
            Datum::Array(types.iter().cloned().map(Datum::Text).collect())
        }),
        Datum::Bool(entry.from_sql),
        Datum::Int8(entry.generic_plans),
        Datum::Int8(entry.custom_plans),
    ])
}

/// `pg_prepared_statement()`.
fn pg_prepared_statement(_: &[Datum]) -> Result<Datum, FuncError> {
    let entries = session_context()
        .map(|context| context.prepared_statements)
        .unwrap_or_default();
    let rows = entries.iter().map(prepared_statement_row).collect();
    Ok(row_array(rows))
}

// -- Timezone functions -----------------------------------------------------

/// A parsed time zone entry loaded from tzdata or the embedded fallback.
struct ZoneEntry {
    name: String,
    zone: TzifZone,
}

/// Recursively collects zone files from a directory.
fn collect_zone_files(
    directory: &Path,
    prefix: &str,
    depth: usize,
    entries: &mut Vec<ZoneEntry>,
) {
    if depth > 10 {
        return;
    }
    let Ok(read_dir) = fs::read_dir(directory) else {
        return;
    };
    let mut names: Vec<_> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if name.starts_with('.') {
            continue;
        }
        let path = directory.join(&name);
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            collect_zone_files(&path, &relative, depth + 1, entries);
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(zone) = TzifZone::parse(&bytes) else {
            continue;
        };
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        entries.push(ZoneEntry {
            name: full_name,
            zone,
        });
    }
}

/// Returns all time zones from `/usr/share/zoneinfo`, or the embedded fallback.
fn zone_entries() -> &'static Vec<ZoneEntry> {
    static ENTRIES: OnceLock<Vec<ZoneEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let mut entries = Vec::new();
        let root = Path::new(DEFAULT_ZONEINFO_ROOT);
        if root.is_dir() {
            collect_zone_files(root, "", 0, &mut entries);
        }
        if entries.is_empty() {
            for (name, bytes) in rusty_types::embedded_tz::EMBEDDED_ZONES {
                if let Ok(zone) = TzifZone::parse(bytes) {
                    entries.push(ZoneEntry {
                        name: (*name).to_owned(),
                        zone,
                    });
                }
            }
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        entries
    })
}

/// Returns the entries of `pg_timezone_names()` at the current instant.
pub fn timezone_names() -> Vec<TimezoneName> {
    let now = unix_now();
    zone_entries()
        .iter()
        .filter_map(|entry| {
            let abbrev = entry.zone.abbreviation_at(now).to_owned();
            if abbrev.len() > 31 {
                return None;
            }
            Some(TimezoneName {
                name: entry.name.clone(),
                abbrev,
                utc_offset: entry.zone.utc_offset_at(now),
                is_dst: entry.zone.is_dst_at(now),
            })
        })
        .collect()
}

/// Collects all known timezone abbreviations from tzdata.
fn all_abbrevs() -> &'static Vec<TimezoneAbbrev> {
    static ABBREVS: OnceLock<Vec<TimezoneAbbrev>> = OnceLock::new();
    ABBREVS.get_or_init(|| {
        let mut map: BTreeMap<String, (i32, bool)> = BTreeMap::new();
        map.insert("UTC".to_owned(), (0, false));
        for entry in zone_entries() {
            for time_type in entry.zone.types() {
                let abbrev = time_type.abbreviation.clone();
                if abbrev.is_empty()
                    || abbrev.len() > 10
                    || !abbrev.bytes().all(|byte| byte.is_ascii_uppercase())
                {
                    continue;
                }
                map.entry(abbrev)
                    .or_insert((time_type.offset, time_type.is_dst));
            }
        }
        map.into_iter()
            .map(|(abbrev, (utc_offset, is_dst))| TimezoneAbbrev {
                abbrev,
                utc_offset,
                is_dst,
            })
            .collect()
    })
}

/// Returns the abbreviations defined by the session's timezone.
pub fn timezone_abbrevs_zone() -> Vec<TimezoneAbbrev> {
    let setting = session_context()
        .and_then(|context| context.setting("timezone").map(str::to_owned))
        .unwrap_or_else(|| "UTC".to_owned());
    let now = unix_now();
    let root = Path::new(DEFAULT_ZONEINFO_ROOT);
    if root.is_dir()
        && let Ok(bytes) = fs::read(root.join(setting.trim()))
        && let Ok(zone) = TzifZone::parse(&bytes)
    {
        let mut map: BTreeMap<String, (i32, bool)> = BTreeMap::new();
        for time_type in zone.types() {
            let abbrev = time_type.abbreviation.clone();
            if abbrev.is_empty() || !abbrev.bytes().all(|byte| byte.is_ascii_uppercase()) {
                continue;
            }
            map.entry(abbrev)
                .or_insert((time_type.offset, time_type.is_dst));
        }
        return map
            .into_iter()
            .map(|(abbrev, (utc_offset, is_dst))| TimezoneAbbrev {
                abbrev,
                utc_offset,
                is_dst,
            })
            .collect();
    }
    let mut database = if root.is_dir() {
        TimeZoneDatabase::new(root)
    } else {
        TimeZoneDatabase::embedded()
    };
    match database.resolve(setting.trim()) {
        Ok(zone) => vec![TimezoneAbbrev {
            abbrev: zone.abbreviation_at(now),
            utc_offset: zone.utc_offset_at(now),
            is_dst: zone.is_dst_at(now),
        }],
        Err(_) => vec![TimezoneAbbrev {
            abbrev: "UTC".to_owned(),
            utc_offset: 0,
            is_dst: false,
        }],
    }
}

/// Returns all abbreviations in PostgreSQL's `pg_timezone_abbrevs` view:
/// the session zone's abbreviations first, then tzdata abbreviations whose
/// name is not already present, sorted by abbreviation.
pub fn timezone_abbrevs() -> Vec<TimezoneAbbrev> {
    let mut map: BTreeMap<String, TimezoneAbbrev> = BTreeMap::new();
    for entry in timezone_abbrevs_zone() {
        map.insert(entry.abbrev.clone(), entry);
    }
    for entry in all_abbrevs() {
        map.entry(entry.abbrev.clone()).or_insert_with(|| entry.clone());
    }
    map.into_values().collect()
}

/// Converts a `TimezoneName` into a composite row.
pub fn timezone_name_row(entry: &TimezoneName) -> Datum {
    composite_row(&[
        Datum::Text(entry.name.clone()),
        Datum::Text(entry.abbrev.clone()),
        Datum::Interval(interval_from_offset(entry.utc_offset)),
        Datum::Bool(entry.is_dst),
    ])
}

/// Converts a `TimezoneAbbrev` into a composite row.
pub fn timezone_abbrev_row(entry: &TimezoneAbbrev) -> Datum {
    composite_row(&[
        Datum::Text(entry.abbrev.clone()),
        Datum::Interval(interval_from_offset(entry.utc_offset)),
        Datum::Bool(entry.is_dst),
    ])
}

/// `pg_timezone_names()`.
fn pg_timezone_names(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = timezone_names().iter().map(timezone_name_row).collect();
    Ok(row_array(rows))
}

/// `pg_timezone_abbrevs()`.
fn pg_timezone_abbrevs(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = timezone_abbrevs().iter().map(timezone_abbrev_row).collect();
    Ok(row_array(rows))
}

/// `pg_timezone_abbrevs_abbrevs()`.
fn pg_timezone_abbrevs_abbrevs(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = all_abbrevs().iter().map(timezone_abbrev_row).collect();
    Ok(row_array(rows))
}

/// `pg_timezone_abbrevs_zone()`.
fn pg_timezone_abbrevs_zone(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = timezone_abbrevs_zone()
        .iter()
        .map(timezone_abbrev_row)
        .collect();
    Ok(row_array(rows))
}

// -- ACL helpers -------------------------------------------------------------

/// Maps an ACL role name to the OID text used by `aclexplode`.
fn acl_role_oid_text(name: &str) -> String {
    if name.is_empty() {
        "0".to_owned()
    } else if name.eq_ignore_ascii_case("postgres") {
        "10".to_owned()
    } else {
        name.to_owned()
    }
}

/// Maps an ACL privilege letter to its PostgreSQL privilege keyword.
fn privilege_keyword(letter: char) -> Option<&'static str> {
    Some(match letter {
        'r' => "SELECT",
        'w' => "UPDATE",
        'a' => "INSERT",
        'd' => "DELETE",
        'D' => "TRUNCATE",
        'x' => "REFERENCES",
        't' => "TRIGGER",
        'X' => "EXECUTE",
        'U' => "USAGE",
        'C' => "CREATE",
        'c' => "CONNECT",
        'T' => "TEMPORARY",
        's' => "SET",
        'A' => "ALTER SYSTEM",
        'm' => "MAINTAIN",
        _ => return None,
    })
}

/// Explodes ACL item strings into grantor/grantee/privilege rows.
pub fn explode_acl(items: &[String]) -> Result<Vec<AclExplodedItem>, FuncError> {
    let mut rows = Vec::new();
    for text in items {
        let item = parse_acl_item(text)?;
        let grantor = acl_role_oid_text(&item.grantor);
        let grantee = acl_role_oid_text(&item.grantee);
        for (letter, is_grantable) in &item.privileges {
            if let Some(privilege_type) = privilege_keyword(*letter) {
                rows.push(AclExplodedItem {
                    grantor: grantor.clone(),
                    grantee: grantee.clone(),
                    privilege_type: privilege_type.to_owned(),
                    is_grantable: *is_grantable,
                });
            }
        }
    }
    Ok(rows)
}

/// `aclexplode(aclitem[])`.
fn aclexplode(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = text_array_arg(args, 0)?;
    let rows = explode_acl(&items)?
        .into_iter()
        .map(|item| {
            composite_row(&[
                Datum::Text(item.grantor),
                Datum::Text(item.grantee),
                Datum::Text(item.privilege_type),
                Datum::Bool(item.is_grantable),
            ])
        })
        .collect();
    Ok(row_array(rows))
}

// -- ACL lookup provider ----------------------------------------------------

/// Callback returning the `aclitem[]` text for `(classid, objid, objsubid)`.
pub type AclProvider =
    std::sync::Arc<dyn Fn(u32, u32, i32) -> Option<Vec<String>> + Send + Sync>;

thread_local! {
    /// Per-thread ACL lookup provider installed by the engine.
    static ACL_PROVIDER: std::cell::RefCell<Option<AclProvider>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs the ACL lookup provider for the current thread.
pub fn set_acl_provider(provider: Option<AclProvider>) {
    ACL_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

/// Returns the ACL provider installed on the current thread.
pub(crate) fn acl_provider() -> Option<AclProvider> {
    ACL_PROVIDER.with(|slot| slot.borrow().clone())
}

/// `pg_get_acl(classid oid, objid oid, objsubid int4)`.
fn pg_get_acl(args: &[Datum]) -> Result<Datum, FuncError> {
    let classid = oid_arg(args, 0)?;
    let objid = oid_arg(args, 1)?;
    let objsubid = match args.get(2) {
        Some(Datum::Int4(value)) => *value,
        Some(Datum::Int2(value)) => i32::from(*value),
        Some(Datum::Int8(value)) => {
            i32::try_from(*value).map_err(|_| FuncError::Overflow)?
        }
        Some(Datum::Oid(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow)?,
        other => return Err(wrong_type("integer", other)),
    };
    if classid == 0 && objid == 0 {
        return Ok(Datum::Null);
    }
    let Some(provider) = acl_provider() else {
        return Ok(Datum::Null);
    };
    let Some(items) = provider(classid, objid, objsubid) else {
        return Ok(Datum::Null);
    };
    Ok(Datum::Array(items.into_iter().map(Datum::Text).collect()))
}

// -- Argument helpers -------------------------------------------------------

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts a text array argument.
fn text_array_arg(args: &[Datum], index: usize) -> Result<Vec<String>, FuncError> {
    let Some(Datum::Array(items)) = args.get(index) else {
        return Err(wrong_type("text[]", args.get(index)));
    };
    items
        .iter()
        .map(|item| match item {
            Datum::Text(value) => Ok(value.clone()),
            other => Err(wrong_type("text", Some(other))),
        })
        .collect()
}

/// Extracts an OID argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => value
            .trim()
            .parse::<u32>()
            .map_err(|_| FuncError::InvalidArgument(format!("invalid oid \"{value}\""))),
        other => Err(wrong_type("oid", other)),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}
