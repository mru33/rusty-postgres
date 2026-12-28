//! Server-side file access functions: `pg_read_file`,
//! `pg_read_binary_file` and `pg_ls_dir`.
//!
//! Relative paths are resolved against the cluster data directory installed
//! by the server through [`crate::set_data_directory`] (or carried in the
//! [`crate::SessionContext`]); absolute paths are used verbatim. PostgreSQL
//! restricts these functions to superusers and to paths inside the data
//! directory unless `pg_read_server_files`/`pg_ls_server_files` role
//! membership is granted; role-based access control is not modeled here.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_INT8, OID_TEXT, OID_TEXT_ARRAY};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;
use crate::session_context::data_directory;

/// Registers the PostgreSQL server-side file functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for (name, args, ret, function) in [
        (
            "pg_read_file",
            &[OID_TEXT][..],
            OID_TEXT,
            pg_read_file as ScalarFn,
        ),
        (
            "pg_read_file",
            &[OID_TEXT, OID_INT8, OID_INT8],
            OID_TEXT,
            pg_read_file_range,
        ),
        (
            "pg_read_file",
            &[OID_TEXT, OID_INT8, OID_INT8, OID_BOOL],
            OID_TEXT,
            pg_read_file_range_missing_ok,
        ),
        (
            "pg_read_binary_file",
            &[OID_TEXT],
            OID_BYTEA,
            pg_read_binary_file,
        ),
        (
            "pg_read_binary_file",
            &[OID_TEXT, OID_INT8, OID_INT8],
            OID_BYTEA,
            pg_read_binary_file_range,
        ),
        (
            "pg_read_binary_file",
            &[OID_TEXT, OID_INT8, OID_INT8, OID_BOOL],
            OID_BYTEA,
            pg_read_binary_file_range_missing_ok,
        ),
        ("pg_ls_dir", &[OID_TEXT], OID_TEXT_ARRAY, pg_ls_dir),
        (
            "pg_ls_dir",
            &[OID_TEXT, OID_BOOL, OID_BOOL],
            OID_TEXT_ARRAY,
            pg_ls_dir_options,
        ),
    ] {
        registry.register_builtin(
            name,
            args,
            ret,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    Ok(())
}

/// Extracts a `text` argument.
fn text_arg(args: &[Datum], index: usize) -> Result<String, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.clone()),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts an `int8` argument, accepting narrower integer types.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts a `boolean` argument.
fn bool_arg(args: &[Datum], index: usize) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        other => Err(wrong_type("boolean", other)),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => FuncError::InvalidArgument(format!(
            "expected {expected}, got {}",
            value.type_name()
        )),
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Resolves a file name against the cluster data directory when relative.
fn resolve_path(name: &str) -> PathBuf {
    let path = Path::new(name);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match data_directory() {
        Some(directory) => Path::new(&directory).join(path),
        None => path.to_path_buf(),
    }
}

/// Formats an I/O error without Rust's trailing `(os error N)` suffix.
fn io_message(error: &std::io::Error) -> String {
    let message = error.to_string();
    match message.find(" (os error ") {
        Some(index) => message[..index].to_owned(),
        None => message,
    }
}

/// Reads a byte range of a file.
///
/// `offset` and `length` are in bytes; `length` of `i64::MAX` reads to the end
/// of the file. Returns `None` when the file does not exist and `missing_ok`
/// is true.
fn read_file(
    name: &str,
    offset: i64,
    length: i64,
    missing_ok: bool,
) -> Result<Option<Vec<u8>>, FuncError> {
    if offset < 0 {
        return Err(FuncError::InvalidArgument(
            "requested starting offset cannot be negative".into(),
        ));
    }
    if length < 0 {
        return Err(FuncError::InvalidArgument(
            "requested length cannot be negative".into(),
        ));
    }
    let path = resolve_path(name);
    let display = path.to_string_lossy().into_owned();
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound && missing_ok => return Ok(None),
        Err(error) => {
            return Err(FuncError::UndefinedFile(format!(
                "could not open file \"{display}\" for reading: {}",
                io_message(&error)
            )));
        }
    };
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if start >= data.len() {
        return Ok(Some(Vec::new()));
    }
    let end = if length == i64::MAX {
        data.len()
    } else {
        let requested = usize::try_from(length).unwrap_or(usize::MAX);
        start.saturating_add(requested).min(data.len())
    };
    Ok(Some(data[start..end].to_vec()))
}

/// Converts file bytes to SQL text, rejecting invalid UTF-8.
fn decode_text(bytes: Vec<u8>) -> Result<String, FuncError> {
    String::from_utf8(bytes).map_err(|error| {
        let valid = error.utf8_error().valid_up_to();
        let byte = error.as_bytes().get(valid).copied().unwrap_or(0);
        FuncError::Runtime {
            sqlstate: "22021",
            message: format!("invalid byte sequence for encoding \"UTF8\": 0x{byte:02x}"),
        }
    })
}

/// Reads text from a file, returning `Datum::Null` when the file is missing
/// and `missing_ok` is true.
fn read_text(
    name: &str,
    offset: i64,
    length: i64,
    missing_ok: bool,
) -> Result<Datum, FuncError> {
    match read_file(name, offset, length, missing_ok)? {
        Some(bytes) => Ok(Datum::Text(decode_text(bytes)?)),
        None => Ok(Datum::Null),
    }
}

/// Reads bytes from a file, returning `Datum::Null` when the file is missing
/// and `missing_ok` is true.
fn read_binary(
    name: &str,
    offset: i64,
    length: i64,
    missing_ok: bool,
) -> Result<Datum, FuncError> {
    match read_file(name, offset, length, missing_ok)? {
        Some(bytes) => Ok(Datum::Bytea(bytes)),
        None => Ok(Datum::Null),
    }
}

/// `pg_read_file(filename text) -> text`.
fn pg_read_file(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    read_text(&name, 0, i64::MAX, false)
}

/// `pg_read_file(filename text, offset bigint, length bigint) -> text`.
fn pg_read_file_range(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let length = int8_arg(args, 2)?;
    read_text(&name, offset, length, false)
}

/// `pg_read_file(filename text, offset bigint, length bigint, missing_ok
/// boolean) -> text`.
fn pg_read_file_range_missing_ok(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let length = int8_arg(args, 2)?;
    let missing_ok = bool_arg(args, 3)?;
    read_text(&name, offset, length, missing_ok)
}

/// `pg_read_binary_file(filename text) -> bytea`.
fn pg_read_binary_file(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    read_binary(&name, 0, i64::MAX, false)
}

/// `pg_read_binary_file(filename text, offset bigint, length bigint) -> bytea`.
fn pg_read_binary_file_range(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let length = int8_arg(args, 2)?;
    read_binary(&name, offset, length, false)
}

/// `pg_read_binary_file(filename text, offset bigint, length bigint, missing_ok
/// boolean) -> bytea`.
fn pg_read_binary_file_range_missing_ok(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let length = int8_arg(args, 2)?;
    let missing_ok = bool_arg(args, 3)?;
    read_binary(&name, offset, length, missing_ok)
}

/// Lists directory entries as a text array.
fn list_directory(
    name: &str,
    missing_ok: bool,
    include_dot_dirs: bool,
) -> Result<Datum, FuncError> {
    let path = resolve_path(name);
    let display = path.to_string_lossy().into_owned();
    let entries = match std::fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound && missing_ok => {
            return Ok(Datum::Array(Vec::new()));
        }
        Err(error) => {
            return Err(FuncError::UndefinedFile(format!(
                "could not open directory \"{display}\": {}",
                io_message(&error)
            )));
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            FuncError::UndefinedFile(format!(
                "could not read directory \"{display}\": {}",
                io_message(&error)
            ))
        })?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    if include_dot_dirs {
        names.push(".".to_owned());
        names.push("..".to_owned());
    }
    names.sort();
    Ok(Datum::Array(
        names.into_iter().map(Datum::Text).collect(),
    ))
}

/// `pg_ls_dir(dirname text) -> text[]`.
fn pg_ls_dir(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    list_directory(&name, false, false)
}

/// `pg_ls_dir(dirname text, missing_ok boolean, include_dot_dirs boolean) ->
/// text[]`.
fn pg_ls_dir_options(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let missing_ok = bool_arg(args, 1)?;
    let include_dot_dirs = bool_arg(args, 2)?;
    list_directory(&name, missing_ok, include_dot_dirs)
}
