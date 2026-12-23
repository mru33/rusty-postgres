//! Server-side backup and restore.
//!
//! [`RustyDumpEngine`] drives [`rusty_dump`] for dumps, archive previews and
//! statement-by-statement restores. [`BackupService`] adds the output-size cap,
//! cancellation checks and progress reporting. The [`BackupEngine`] trait is
//! the seam used by tests.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusty_client::{Client, ClientError, ClientOptions, SslMode};
use rusty_dump::DumpError;
use rusty_dump::archive::{self, Archive, Record};
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, RenderOptions};
use rusty_dump::files::{self, DirectoryDataWriter, TarDataWriter};
use rusty_dump::stream::{self, CustomWriter, DataMode, PlainWriter};

use crate::cancel::CancelFlag;
use crate::error::{Error, Result};
use crate::json::Value;
use crate::profiles::{ConnectionProfile, SecretCipher};

/// Download/upload format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// Plain SQL text.
    Plain,
    /// Rusty custom archive.
    Custom,
    /// Tar archive with a TOC and data files.
    Tar,
    /// Directory archive, packaged as tar for download.
    Directory,
}

impl ArchiveFormat {
    /// Parses a format name.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "plain" | "sql" => Some(Self::Plain),
            "custom" => Some(Self::Custom),
            "tar" => Some(Self::Tar),
            "directory" => Some(Self::Directory),
            _ => None,
        }
    }

    /// Name used in JSON and file names.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Custom => "custom",
            Self::Tar => "tar",
            Self::Directory => "directory",
        }
    }

    /// File extension for downloads.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Plain => "sql",
            Self::Custom => "dump",
            Self::Tar | Self::Directory => "tar",
        }
    }

    /// Response content type.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Plain => "application/sql",
            Self::Custom => "application/octet-stream",
            Self::Tar | Self::Directory => "application/x-tar",
        }
    }
}

/// One backup request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpRequest {
    /// Output format.
    pub format: ArchiveFormat,
    /// Dump schema definitions only.
    pub schema_only: bool,
    /// Dump data only.
    pub data_only: bool,
    /// Restrict to these tables.
    pub tables: Vec<String>,
}

impl Default for DumpRequest {
    fn default() -> Self {
        Self {
            format: ArchiveFormat::Plain,
            schema_only: false,
            data_only: false,
            tables: Vec::new(),
        }
    }
}

impl DumpRequest {
    /// Parses a JSON request body.
    pub fn from_json(body: &Value) -> Result<Self> {
        let format = match body.get("format") {
            Some(value) => value
                .as_str()
                .and_then(ArchiveFormat::parse)
                .ok_or_else(|| {
                    Error::bad_request("format must be plain, custom, tar or directory")
                })?,
            None => ArchiveFormat::Plain,
        };
        let schema_only = body
            .get("schema_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let data_only = body
            .get("data_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if schema_only && data_only {
            return Err(Error::bad_request(
                "schema_only and data_only cannot both be true",
            ));
        }
        let tables = match body.get("tables") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut tables = Vec::with_capacity(items.len());
                for item in items {
                    let table = item
                        .as_str()
                        .filter(|table| !table.trim().is_empty())
                        .ok_or_else(|| Error::bad_request("tables must be strings"))?;
                    tables.push(table.to_owned());
                }
                tables
            }
            Some(_) => return Err(Error::bad_request("tables must be an array")),
        };
        Ok(Self {
            format,
            schema_only,
            data_only,
            tables,
        })
    }
}

/// Restore options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreSettings {
    /// Wrap the restore in one transaction and roll back on error.
    pub single_transaction: bool,
}

/// Limits applied to backup and restore requests.
#[derive(Debug, Clone, Copy)]
pub struct BackupLimits {
    /// Maximum bytes written by one dump.
    pub max_dump_bytes: u64,
    /// Maximum uploaded archive size.
    pub max_upload_bytes: usize,
    /// Maximum retained jobs per user.
    pub jobs_per_user: usize,
}

impl Default for BackupLimits {
    fn default() -> Self {
        Self {
            max_dump_bytes: 512 * 1024 * 1024,
            max_upload_bytes: 512 * 1024 * 1024,
            jobs_per_user: 32,
        }
    }
}

/// Summary of a completed dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpSummary {
    /// Bytes written.
    pub bytes: u64,
}

/// Summary of a completed restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreSummary {
    /// Statements or archive records applied.
    pub statements: u64,
}

/// Produces and applies archives.
pub trait BackupEngine: Send + Sync {
    /// Writes a dump to `out`.
    fn dump(
        &self,
        profile: &ConnectionProfile,
        request: &DumpRequest,
        out: &mut dyn Write,
        cancel: &CancelFlag,
    ) -> Result<()>;

    /// Returns human-readable archive objects for the preview endpoint.
    fn preview(
        &self,
        profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
    ) -> Result<Vec<String>>;

    /// Applies an archive, reporting `(processed, total)`.
    fn restore(
        &self,
        profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
        settings: &RestoreSettings,
        progress: &dyn Fn(u64, u64),
        cancel: &CancelFlag,
    ) -> Result<RestoreSummary>;
}

/// Backup/restore facade with limits and progress tracking.
pub struct BackupService {
    engine: Arc<dyn BackupEngine>,
    limits: BackupLimits,
}

impl BackupService {
    /// Creates a service around `engine`.
    pub fn new(engine: Arc<dyn BackupEngine>, limits: BackupLimits) -> Self {
        Self { engine, limits }
    }

    /// Configured limits.
    pub fn limits(&self) -> BackupLimits {
        self.limits
    }

    /// Runs a dump through a size-limited, cancellable writer.
    pub fn dump(
        &self,
        profile: &ConnectionProfile,
        request: &DumpRequest,
        out: &mut dyn Write,
        progress: &dyn Fn(u64),
        cancel: &CancelFlag,
    ) -> Result<DumpSummary> {
        let mut writer = TrackedWriter::new(out, self.limits.max_dump_bytes, cancel, progress);
        let outcome = self.engine.dump(profile, request, &mut writer, cancel);
        if cancel.is_cancelled() {
            return Err(query_cancelled());
        }
        if writer.limit_hit {
            return Err(Error::bad_gateway("backup exceeded the size limit"));
        }
        outcome?;
        writer
            .flush()
            .map_err(|_| Error::internal("backup output failed"))?;
        Ok(DumpSummary {
            bytes: writer.written,
        })
    }

    /// Lists archive objects.
    pub fn preview(
        &self,
        profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
    ) -> Result<Vec<String>> {
        self.engine.preview(profile, archive_path, format)
    }

    /// Applies an archive.
    pub fn restore(
        &self,
        profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
        settings: &RestoreSettings,
        progress: &dyn Fn(u64, u64),
        cancel: &CancelFlag,
    ) -> Result<RestoreSummary> {
        self.engine
            .restore(profile, archive_path, format, settings, progress, cancel)
    }
}

impl std::fmt::Debug for BackupService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupService")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

struct TrackedWriter<'a> {
    inner: &'a mut dyn Write,
    written: u64,
    max: u64,
    limit_hit: bool,
    cancel: &'a CancelFlag,
    progress: &'a dyn Fn(u64),
}

impl<'a> TrackedWriter<'a> {
    fn new(
        inner: &'a mut dyn Write,
        max: u64,
        cancel: &'a CancelFlag,
        progress: &'a dyn Fn(u64),
    ) -> Self {
        Self {
            inner,
            written: 0,
            max,
            limit_hit: false,
            cancel,
            progress,
        }
    }
}

impl Write for TrackedWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::other("query cancelled"));
        }
        if self.written.saturating_add(buffer.len() as u64) > self.max {
            self.limit_hit = true;
            return Err(std::io::Error::other("backup size limit exceeded"));
        }
        let written = self.inner.write(buffer)?;
        self.written = self.written.saturating_add(written as u64);
        (self.progress)(self.written);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Creates a private temporary file with a random name.
pub fn create_temp_file(prefix: &str) -> Result<(PathBuf, File)> {
    let directory = std::env::temp_dir();
    for _ in 0..16 {
        let path = directory.join(format!("pgadmin-{prefix}-{}", crate::random::token(12)));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(Error::internal("could not create a temporary file")),
        }
    }
    Err(Error::internal("could not create a temporary file"))
}

/// [`BackupEngine`] backed by `rusty_dump` and `rusty_client`.
pub struct RustyDumpEngine {
    cipher: Arc<dyn SecretCipher>,
    connect_timeout: Duration,
}

impl RustyDumpEngine {
    /// Creates an engine that opens profile passwords with `cipher`.
    pub fn new(cipher: Arc<dyn SecretCipher>, connect_timeout: Duration) -> Self {
        Self {
            cipher,
            connect_timeout,
        }
    }

    fn options(&self, profile: &ConnectionProfile) -> Result<ClientOptions> {
        let password = profile.reveal_password(self.cipher.as_ref())?;
        let mut options = ClientOptions::new(profile.user())
            .with_host(profile.host())
            .with_port(profile.port())
            .with_database(profile.database())
            .with_application_name("pgadmin_server")
            .with_connect_timeout(self.connect_timeout)
            .with_sslmode(SslMode::Disable);
        if let Some(password) = password {
            options = options.with_password(password);
        }
        Ok(options)
    }
}

impl std::fmt::Debug for RustyDumpEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustyDumpEngine")
            .field("connect_timeout", &self.connect_timeout)
            .finish_non_exhaustive()
    }
}

impl BackupEngine for RustyDumpEngine {
    fn dump(
        &self,
        profile: &ConnectionProfile,
        request: &DumpRequest,
        out: &mut dyn Write,
        cancel: &CancelFlag,
    ) -> Result<()> {
        let options = self.options(profile)?;
        let client = Client::connect(options).map_err(map_client_error)?;
        let mut snapshot =
            Snapshot::begin_in(client, profile.database()).map_err(map_dump_error)?;
        let catalog = snapshot.discover().map_err(map_dump_error)?;
        let render = RenderOptions {
            schema_only: request.schema_only,
            data_only: request.data_only,
            tables: request.tables.clone(),
            ..RenderOptions::default()
        };
        let plan = emit::plan_dump(&catalog, &render);
        let mode = DataMode::from(&render);

        match request.format {
            ArchiveFormat::Plain => {
                let drops = plan.drops(false).into_iter().cloned().collect();
                let mut writer = PlainWriter::new(&mut *out, render.clone(), drops);
                stream::stream_dump(&plan, &mut snapshot, &mut writer, &mode)
                    .map_err(map_dump_error)?;
            }
            ArchiveFormat::Custom => {
                let mut writer = CustomWriter::new(&mut *out).map_err(map_dump_error)?;
                stream::stream_dump(&plan, &mut snapshot, &mut writer, &mode)
                    .map_err(map_dump_error)?;
            }
            ArchiveFormat::Tar => {
                write_tar(&plan, &mut snapshot, out, &mode)?;
            }
            ArchiveFormat::Directory => {
                write_directory_as_tar(&plan, &mut snapshot, out, &mode)?;
            }
        }
        if cancel.is_cancelled() {
            return Err(query_cancelled());
        }
        snapshot.finish().map_err(map_dump_error)?;
        Ok(())
    }

    fn preview(
        &self,
        _profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
    ) -> Result<Vec<String>> {
        match format {
            ArchiveFormat::Plain => {
                let text = std::fs::read_to_string(archive_path)
                    .map_err(|_| Error::bad_request("invalid plain SQL archive"))?;
                let statements = split_sql_statements(&text);
                Ok(vec![format!("SQL script: {} statements", statements.len())])
            }
            ArchiveFormat::Custom => {
                let mut file = File::open(archive_path)
                    .map_err(|_| Error::bad_request("archive is not readable"))?;
                let archive = archive::read(&mut file)
                    .map_err(|_| Error::bad_request("invalid custom archive"))?;
                let mut listing = Vec::new();
                rusty_dump::restore::write_listing(&mut listing, &archive)
                    .map_err(|_| Error::internal("could not list the archive"))?;
                Ok(String::from_utf8_lossy(&listing)
                    .lines()
                    .map(str::to_owned)
                    .collect())
            }
            ArchiveFormat::Tar | ArchiveFormat::Directory => {
                let file = File::open(archive_path)
                    .map_err(|_| Error::bad_request("archive is not readable"))?;
                let files =
                    files::read_tar(file).map_err(|_| Error::bad_request("invalid tar archive"))?;
                let mut listing = Vec::new();
                rusty_dump::restore::write_listing(&mut listing, &files.archive)
                    .map_err(|_| Error::internal("could not list the archive"))?;
                Ok(String::from_utf8_lossy(&listing)
                    .lines()
                    .map(str::to_owned)
                    .collect())
            }
        }
    }

    fn restore(
        &self,
        profile: &ConnectionProfile,
        archive_path: &Path,
        format: ArchiveFormat,
        settings: &RestoreSettings,
        progress: &dyn Fn(u64, u64),
        cancel: &CancelFlag,
    ) -> Result<RestoreSummary> {
        let options = self.options(profile)?;
        let mut client = Client::connect(options).map_err(map_client_error)?;
        let outcome = restore_with_client(
            &mut client,
            archive_path,
            format,
            settings,
            progress,
            cancel,
        );
        let _ = client.close();
        outcome
    }
}

fn write_tar(
    plan: &emit::DumpPlan,
    snapshot: &mut Snapshot,
    out: &mut dyn Write,
    mode: &DataMode,
) -> Result<()> {
    let mut writer = out;
    {
        let mut tar_writer = TarDataWriter::new(&mut writer);
        stream::stream_table_data(plan, snapshot, &mut tar_writer, mode).map_err(map_dump_error)?;
    }
    let toc = plan.to_archive();
    let mut toc_bytes = Vec::new();
    archive::write(&mut toc_bytes, &toc)
        .map_err(|_| Error::internal("could not write the archive TOC"))?;
    rusty_dump::tar::write_member(&mut writer, files::TOC_NAME, &toc_bytes)
        .map_err(|_| Error::internal("could not write the archive"))?;
    rusty_dump::tar::finish(&mut writer)
        .map_err(|_| Error::internal("could not finish the archive"))?;
    Ok(())
}

fn write_directory_as_tar(
    plan: &emit::DumpPlan,
    snapshot: &mut Snapshot,
    out: &mut dyn Write,
    mode: &DataMode,
) -> Result<()> {
    let directory =
        std::env::temp_dir().join(format!("pgadmin-directory-{}", crate::random::token(12)));
    std::fs::create_dir_all(&directory)
        .map_err(|_| Error::internal("could not create directory"))?;
    let result = (|| -> Result<()> {
        let toc = plan.to_archive();
        let mut toc_bytes = Vec::new();
        archive::write(&mut toc_bytes, &toc)
            .map_err(|_| Error::internal("could not write the archive TOC"))?;
        std::fs::write(directory.join(files::TOC_NAME), &toc_bytes)
            .map_err(|_| Error::internal("could not write archive TOC"))?;
        {
            let mut writer = DirectoryDataWriter::new(directory.clone());
            stream::stream_table_data(plan, snapshot, &mut writer, mode).map_err(map_dump_error)?;
        }
        let mut writer = out;
        rusty_dump::tar::write_member(&mut writer, files::TOC_NAME, &toc_bytes)
            .map_err(|_| Error::internal("could not write the archive"))?;
        let mut index = 1u32;
        loop {
            let path = directory.join(format!("{index}.dat"));
            if !path.exists() {
                break;
            }
            let data =
                std::fs::read(&path).map_err(|_| Error::internal("could not read archive"))?;
            rusty_dump::tar::write_member(&mut writer, &format!("{index}.dat"), &data)
                .map_err(|_| Error::internal("could not write the archive"))?;
            index += 1;
        }
        rusty_dump::tar::finish(&mut writer)
            .map_err(|_| Error::internal("could not finish the archive"))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&directory);
    result
}

fn restore_with_client(
    client: &mut Client,
    archive_path: &Path,
    format: ArchiveFormat,
    settings: &RestoreSettings,
    progress: &dyn Fn(u64, u64),
    cancel: &CancelFlag,
) -> Result<RestoreSummary> {
    client
        .simple_query("SET standard_conforming_strings = on")
        .map_err(map_client_error)?;
    let _ = client.simple_query("SET check_function_bodies = false");
    client
        .simple_query("SET search_path = ''")
        .map_err(map_client_error)?;
    if settings.single_transaction {
        client.simple_query("BEGIN").map_err(map_client_error)?;
    }
    let outcome = apply_archive(client, archive_path, format, progress, cancel);
    match outcome {
        Ok(summary) => {
            if settings.single_transaction {
                client.simple_query("COMMIT").map_err(map_client_error)?;
            }
            Ok(summary)
        }
        Err(error) => {
            if settings.single_transaction {
                let _ = client.simple_query("ROLLBACK");
            }
            Err(error)
        }
    }
}

fn apply_archive(
    client: &mut Client,
    archive_path: &Path,
    format: ArchiveFormat,
    progress: &dyn Fn(u64, u64),
    cancel: &CancelFlag,
) -> Result<RestoreSummary> {
    match format {
        ArchiveFormat::Plain => {
            let text = std::fs::read_to_string(archive_path)
                .map_err(|_| Error::bad_request("invalid plain SQL archive"))?;
            let statements = split_sql_statements(&text);
            let total = statements.len() as u64;
            for (index, statement) in statements.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(query_cancelled());
                }
                client.simple_query(statement).map_err(map_client_error)?;
                progress(index as u64 + 1, total);
            }
            Ok(RestoreSummary { statements: total })
        }
        ArchiveFormat::Custom | ArchiveFormat::Tar | ArchiveFormat::Directory => {
            let archive = read_archive(archive_path, format)?;
            let total = archive.records.len() as u64;
            for (index, record) in archive.records.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(query_cancelled());
                }
                match record {
                    Record::Entry(entry) => {
                        if !entry.sql.trim().is_empty() {
                            client.simple_query(&entry.sql).map_err(map_client_error)?;
                        }
                    }
                    Record::Data(block) => {
                        if block.sql.is_empty() {
                            let sql = std::str::from_utf8(&block.data).map_err(|_| {
                                Error::bad_request("archive INSERT data is not valid UTF-8")
                            })?;
                            client.simple_query(sql).map_err(map_client_error)?;
                        } else {
                            client
                                .copy_in(&block.sql, &block.data)
                                .map_err(map_client_error)?;
                        }
                    }
                }
                progress(index as u64 + 1, total);
            }
            Ok(RestoreSummary { statements: total })
        }
    }
}

fn read_archive(path: &Path, format: ArchiveFormat) -> Result<Archive> {
    match format {
        ArchiveFormat::Custom => {
            let mut file =
                File::open(path).map_err(|_| Error::bad_request("archive is not readable"))?;
            archive::read(&mut file).map_err(|_| Error::bad_request("invalid custom archive"))
        }
        ArchiveFormat::Tar | ArchiveFormat::Directory => {
            let file =
                File::open(path).map_err(|_| Error::bad_request("archive is not readable"))?;
            files::read_tar(file)
                .map(|files| files.archive)
                .map_err(|_| Error::bad_request("invalid tar archive"))
        }
        ArchiveFormat::Plain => Err(Error::bad_request("plain SQL is not an archive")),
    }
}

/// Detects an uploaded archive format from its bytes.
pub fn detect_format(bytes: &[u8]) -> Option<ArchiveFormat> {
    if archive::is_archive(bytes) {
        Some(ArchiveFormat::Custom)
    } else if files::is_tar(bytes) {
        Some(ArchiveFormat::Tar)
    } else {
        std::str::from_utf8(bytes)
            .ok()
            .map(|_| ArchiveFormat::Plain)
    }
}

/// Splits plain SQL into statements, ignoring semicolons in strings, quoted
/// identifiers, dollar-quoted bodies and comments.
pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => index = skip_quoted(bytes, index, b'\''),
            b'"' => index = skip_quoted(bytes, index, b'"'),
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => index = skip_block_comment(bytes, index),
            b'$' => match dollar_tag_end(bytes, index) {
                Some(tag_end) => {
                    let delimiter = &bytes[index..=tag_end];
                    index = find_bytes(&bytes[tag_end + 1..], delimiter)
                        .map(|offset| tag_end + 1 + offset + delimiter.len())
                        .unwrap_or(bytes.len());
                }
                None => index += 1,
            },
            b';' => {
                let statement = sql[start..=index].trim();
                if !statement.is_empty() {
                    statements.push(statement.to_owned());
                }
                start = index + 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    let tail = sql[start..].trim();
    if !tail.is_empty() {
        statements.push(tail.to_owned());
    }
    statements
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut depth = 1usize;
    let mut index = start + 2;
    while index < bytes.len() && depth > 0 {
        if bytes[index..].starts_with(b"/*") {
            depth += 1;
            index += 2;
        } else if bytes[index..].starts_with(b"*/") {
            depth -= 1;
            index += 2;
        } else {
            index += 1;
        }
    }
    index
}

fn dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    (bytes.get(index) == Some(&b'$')).then_some(index)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn query_cancelled() -> Error {
    Error::new(400, "query cancelled").with_code("57014")
}

fn map_client_error(error: ClientError) -> Error {
    match error {
        ClientError::Db {
            severity,
            code,
            message,
            ..
        } => Error::new(400, format!("{severity} {code}: {message}")).with_code(code),
        ClientError::Timeout => Error::gateway_timeout("database operation timed out"),
        _ => Error::bad_gateway("database operation failed"),
    }
}

fn map_dump_error(error: DumpError) -> Error {
    match error {
        DumpError::Client(error) => map_client_error(error),
        DumpError::InvalidOption(message) => Error::bad_request(message),
        DumpError::Archive(_) => Error::bad_request("invalid archive"),
        DumpError::Unsupported(_) => Error::bad_gateway("the database does not support this dump"),
        _ => Error::bad_gateway("database dump failed"),
    }
}
