//! File-backed connection profile storage.
//!
//! The store keeps profiles in memory and rewrites the JSON file after every
//! mutation. Writes are atomic: the new document is written to a temporary file
//! in the same directory, synced, renamed over the destination, and (on Unix)
//! the parent directory is synced. On any failure the temporary file is removed
//! and the in-memory state is left unchanged.
//!
//! Passwords are stored only as the sealed envelope produced by
//! [`SecretCipher`]; the plaintext is never written.
//!
//! # Schema
//!
//! ```json
//! {
//!   "version": 1,
//!   "next_id": 2,
//!   "profiles": [
//!     {
//!       "id": 1,
//!       "name": "local",
//!       "host": "127.0.0.1",
//!       "port": 5432,
//!       "user": "postgres",
//!       "database": "postgres",
//!       "password": "<sealed envelope or null>",
//!       "read_only": true
//!     }
//!   ]
//! }
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::json::{self, Value};
use crate::profiles::{
    ConnectionProfile, NewProfile, ProfileStore, SecretCipher, ensure_unique_name, seal_update,
};

/// Environment variable selecting the profile file.
pub const PROFILES_ENV: &str = "PGADMIN_PROFILES";
/// Default profile file, relative to the process working directory.
pub const DEFAULT_PROFILES_FILE: &str = "pgadmin-profiles.json";
/// Current on-disk schema version.
pub const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone)]
struct FileState {
    profiles: Vec<ConnectionProfile>,
    next_id: u64,
}

impl FileState {
    fn empty() -> Self {
        Self {
            profiles: Vec::new(),
            next_id: 1,
        }
    }
}

/// [`ProfileStore`] persisted to a JSON file.
pub struct FileProfileStore {
    path: PathBuf,
    cipher: Arc<dyn SecretCipher>,
    state: Mutex<FileState>,
}

impl FileProfileStore {
    /// Opens (or creates lazily) the store at `path`.
    ///
    /// An existing file is parsed and validated; corruption returns an error.
    pub fn open(path: impl Into<PathBuf>, cipher: Arc<dyn SecretCipher>) -> Result<Self> {
        let path = path.into();
        let state = if path.exists() {
            load(&path, cipher.as_ref())?
        } else {
            FileState::empty()
        };
        Ok(Self {
            path,
            cipher,
            state: Mutex::new(state),
        })
    }

    /// Opens the store selected by [`PROFILES_ENV`], or
    /// [`DEFAULT_PROFILES_FILE`].
    pub fn from_env(cipher: Arc<dyn SecretCipher>) -> Result<Self> {
        let path = std::env::var(PROFILES_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PROFILES_FILE));
        Self::open(path, cipher)
    }

    /// Path of the backing file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the cipher used for passwords.
    pub fn cipher(&self) -> &Arc<dyn SecretCipher> {
        &self.cipher
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FileState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mutate<T>(&self, change: impl FnOnce(&mut FileState) -> Result<T>) -> Result<T> {
        let mut guard = self.lock();
        let mut candidate = guard.clone();
        let output = change(&mut candidate)?;
        write_atomically(&self.path, &serialize(&candidate))?;
        *guard = candidate;
        Ok(output)
    }
}

impl std::fmt::Debug for FileProfileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileProfileStore")
            .field("path", &self.path)
            .field("count", &self.lock().profiles.len())
            .finish_non_exhaustive()
    }
}

impl ProfileStore for FileProfileStore {
    fn list(&self) -> Vec<ConnectionProfile> {
        self.lock().profiles.clone()
    }

    fn get(&self, id: u64) -> Option<ConnectionProfile> {
        self.lock()
            .profiles
            .iter()
            .find(|profile| profile.id() == id)
            .cloned()
    }

    fn create(&self, profile: NewProfile) -> Result<ConnectionProfile> {
        profile.validate()?;
        let cipher = Arc::clone(&self.cipher);
        self.mutate(|state| {
            ensure_unique_name(&state.profiles, profile.name.trim(), None)?;
            let sealed_password = match &profile.password {
                Some(password) if !password.is_empty() => Some(cipher.seal(password)?),
                _ => None,
            };
            let stored = ConnectionProfile::from_parts(
                state.next_id,
                profile.name.trim().to_owned(),
                profile.host.trim().to_owned(),
                profile.port,
                profile.user.trim().to_owned(),
                profile.database.trim().to_owned(),
                sealed_password,
                profile.read_only,
            );
            state.next_id += 1;
            state.profiles.push(stored.clone());
            Ok(stored)
        })
    }

    fn update(&self, id: u64, profile: NewProfile) -> Result<ConnectionProfile> {
        profile.validate()?;
        let cipher = Arc::clone(&self.cipher);
        self.mutate(|state| {
            ensure_unique_name(&state.profiles, profile.name.trim(), Some(id))?;
            let index = state
                .profiles
                .iter()
                .position(|existing| existing.id() == id)
                .ok_or_else(|| Error::not_found("server profile not found"))?;
            let sealed_password = seal_update(&cipher, &profile, &state.profiles[index])?;
            let updated = ConnectionProfile::from_parts(
                id,
                profile.name.trim().to_owned(),
                profile.host.trim().to_owned(),
                profile.port,
                profile.user.trim().to_owned(),
                profile.database.trim().to_owned(),
                sealed_password,
                profile.read_only,
            );
            state.profiles[index] = updated.clone();
            Ok(updated)
        })
    }

    fn delete(&self, id: u64) -> Result<bool> {
        self.mutate(|state| {
            let before = state.profiles.len();
            state.profiles.retain(|profile| profile.id() != id);
            Ok(state.profiles.len() != before)
        })
    }
}

fn serialize(state: &FileState) -> Vec<u8> {
    let profiles = Value::array(state.profiles.iter().map(|profile| {
        Value::object([
            ("id", Value::from(profile.id())),
            ("name", Value::from(profile.name())),
            ("host", Value::from(profile.host())),
            ("port", Value::from(u64::from(profile.port()))),
            ("user", Value::from(profile.user())),
            ("database", Value::from(profile.database())),
            (
                "password",
                match profile.sealed_password() {
                    Some(sealed) => Value::from(sealed),
                    None => Value::Null,
                },
            ),
            ("read_only", Value::from(profile.read_only())),
        ])
    }));
    let document = Value::object([
        ("version", Value::from(SCHEMA_VERSION)),
        ("next_id", Value::from(state.next_id)),
        ("profiles", profiles),
    ]);
    let mut bytes = document.to_json().into_bytes();
    bytes.push(b'\n');
    bytes
}

fn load(path: &Path, cipher: &dyn SecretCipher) -> Result<FileState> {
    let text = fs::read_to_string(path)
        .map_err(|error| store_error(path, format!("could not read file: {error}")))?;
    let document =
        json::parse(&text).map_err(|error| store_error(path, format!("invalid JSON: {error}")))?;
    let version = document
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| store_error(path, "missing schema version"))?;
    if version != SCHEMA_VERSION {
        return Err(store_error(
            path,
            format!("unsupported schema version {version}"),
        ));
    }
    let entries = match document.get("profiles") {
        Some(Value::Array(entries)) => entries,
        _ => return Err(store_error(path, "missing profiles array")),
    };

    let mut profiles = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let profile = parse_profile(entry, cipher)
            .map_err(|reason| store_error(path, format!("profile {index}: {reason}")))?;
        if profiles
            .iter()
            .any(|existing: &ConnectionProfile| existing.id() == profile.id())
        {
            return Err(store_error(
                path,
                format!("duplicate profile id {}", profile.id()),
            ));
        }
        if let Err(error) = ensure_unique_name(&profiles, profile.name(), None) {
            return Err(store_error(path, error.message()));
        }
        profiles.push(profile);
    }

    let highest = profiles
        .iter()
        .map(ConnectionProfile::id)
        .max()
        .unwrap_or(0);
    let next_id = document
        .get("next_id")
        .and_then(Value::as_u64)
        .unwrap_or(highest + 1)
        .max(highest + 1);
    Ok(FileState { profiles, next_id })
}

fn parse_profile(
    value: &Value,
    cipher: &dyn SecretCipher,
) -> std::result::Result<ConnectionProfile, String> {
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| "id must be a positive integer".to_owned())?;
    let name = required_string(value, "name")?;
    let host = required_string(value, "host")?;
    let user = required_string(value, "user")?;
    let database = required_string(value, "database")?;
    let port = value
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| (1..=65535).contains(port))
        .ok_or_else(|| "port must be between 1 and 65535".to_owned())? as u16;
    let read_only = value
        .get("read_only")
        .and_then(Value::as_bool)
        .ok_or_else(|| "read_only must be a boolean".to_owned())?;
    let sealed_password = match value.get("password") {
        None | Some(Value::Null) => None,
        Some(Value::String(sealed)) => {
            cipher
                .validate(sealed)
                .map_err(|error| format!("invalid password envelope: {}", error.message()))?;
            Some(sealed.clone())
        }
        Some(_) => return Err("password must be a string or null".to_owned()),
    };

    let input = NewProfile {
        name: name.to_owned(),
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        database: database.to_owned(),
        password: None,
        read_only,
    };
    input
        .validate()
        .map_err(|error| error.message().to_owned())?;
    Ok(ConnectionProfile::from_parts(
        id,
        name.to_owned(),
        host.to_owned(),
        port,
        user.to_owned(),
        database.to_owned(),
        sealed_password,
        read_only,
    ))
}

fn required_string<'a>(value: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{key} must be a non-empty string"))
}

fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent)
            .map_err(|error| store_error(path, format!("could not create directory: {error}")))?;
    }
    let directory = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("profiles.json");
    let temporary = path.with_file_name(format!(".{file_name}.tmp-{}", crate::random::token(8)));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        #[cfg(unix)]
        {
            File::open(directory)?.sync_all()?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(store_error(path, format!("could not write file: {error}")));
    }
    Ok(())
}

fn store_error(path: &Path, message: impl std::fmt::Display) -> Error {
    Error::internal(format!("profile store {}: {message}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cipher::AeadCipher;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("pgadmin-profiles-{}", crate::random::token(8)));
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cipher() -> Arc<dyn SecretCipher> {
        Arc::new(AeadCipher::for_tests(b"operator secret"))
    }

    fn new_profile(name: &str, password: Option<&str>) -> NewProfile {
        NewProfile {
            name: name.to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 5432,
            user: "postgres".to_owned(),
            database: "postgres".to_owned(),
            password: password.map(str::to_owned),
            read_only: true,
        }
    }

    #[test]
    fn profiles_roundtrip_across_restart() {
        let dir = TempDir::new();
        let path = dir.path().join("profiles.json");
        let cipher = cipher();
        let store = FileProfileStore::open(&path, Arc::clone(&cipher)).expect("open");
        let created = store
            .create(new_profile("local", Some("hunter2")))
            .expect("create");
        drop(store);

        let text = fs::read_to_string(&path).expect("read");
        assert!(!text.contains("hunter2"), "plaintext must not reach disk");
        assert!(text.contains("\"version\":1"));
        assert!(text.contains(created.sealed_password().expect("sealed")));

        let reopened = FileProfileStore::open(&path, Arc::clone(&cipher)).expect("reopen");
        let loaded = reopened.get(created.id()).expect("loaded");
        assert_eq!(loaded.name(), "local");
        assert_eq!(loaded.port(), 5432);
        assert!(loaded.read_only());
        assert_eq!(
            loaded
                .reveal_password(cipher.as_ref())
                .expect("reveal")
                .as_deref(),
            Some("hunter2")
        );
    }

    #[test]
    fn update_and_delete_persist() {
        let dir = TempDir::new();
        let path = dir.path().join("profiles.json");
        let cipher = cipher();
        let store = FileProfileStore::open(&path, Arc::clone(&cipher)).expect("open");
        let created = store.create(new_profile("local", None)).expect("create");

        let mut update = new_profile("renamed", Some("secret"));
        update.host = "db.example".to_owned();
        update.port = 6543;
        let updated = store.update(created.id(), update).expect("update");
        assert_eq!(updated.name(), "renamed");
        assert_eq!(updated.host(), "db.example");
        assert_eq!(updated.port(), 6543);
        assert!(updated.has_password());
        drop(store);

        let reopened = FileProfileStore::open(&path, Arc::clone(&cipher)).expect("reopen");
        let loaded = reopened.get(created.id()).expect("loaded");
        assert_eq!(loaded.name(), "renamed");
        assert_eq!(loaded.host(), "db.example");
        assert!(reopened.delete(created.id()).expect("delete"));
        assert!(!reopened.delete(created.id()).expect("delete again"));
        drop(reopened);

        let reopened = FileProfileStore::open(&path, cipher).expect("reopen");
        assert!(reopened.get(created.id()).is_none());
        assert!(reopened.list().is_empty());
    }

    #[test]
    fn corrupt_json_returns_a_clear_error() {
        let dir = TempDir::new();
        let path = dir.path().join("profiles.json");
        fs::write(&path, b"{ this is not json").expect("write");
        let error = FileProfileStore::open(&path, cipher()).expect_err("corrupt");
        assert_eq!(error.status(), 500);
        assert!(
            error.message().contains("invalid JSON"),
            "{}",
            error.message()
        );

        fs::write(&path, br#"{"version":99,"profiles":[]}"#).expect("write");
        let error = FileProfileStore::open(&path, cipher()).expect_err("version");
        assert!(error.message().contains("unsupported schema version"));
    }

    #[test]
    fn invalid_password_envelope_is_rejected_on_load() {
        let dir = TempDir::new();
        let path = dir.path().join("profiles.json");
        fs::write(
            &path,
            br#"{"version":1,"next_id":2,"profiles":[{"id":1,"name":"a","host":"h","port":5432,"user":"u","database":"d","password":"not-an-envelope","read_only":true}]}"#,
        )
        .expect("write");
        let error = FileProfileStore::open(&path, cipher()).expect_err("bad envelope");
        assert!(
            error.message().contains("invalid password envelope"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn failed_atomic_write_keeps_memory_and_leaves_no_temp_file() {
        let dir = TempDir::new();
        let path = dir.path().join("profiles.json");
        let store = FileProfileStore::open(&path, cipher()).expect("open");
        let first = store.create(new_profile("first", None)).expect("create");

        // Force the final rename to fail by replacing the file with a directory.
        fs::remove_file(&path).expect("remove file");
        fs::create_dir(&path).expect("directory");

        let error = store
            .create(new_profile("second", None))
            .expect_err("write fails");
        assert_eq!(error.status(), 500);
        assert!(store.get(first.id()).is_some(), "memory is unchanged");
        assert!(
            store.get(first.id() + 1).is_none(),
            "failed write is not committed"
        );
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files: {leftovers:?}");
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let dir = TempDir::new();
        let store =
            FileProfileStore::open(dir.path().join("profiles.json"), cipher()).expect("open");
        store.create(new_profile("Prod", None)).expect("create");
        let error = store
            .create(new_profile("prod", None))
            .expect_err("duplicate");
        assert_eq!(error.status(), 409);
    }
}
