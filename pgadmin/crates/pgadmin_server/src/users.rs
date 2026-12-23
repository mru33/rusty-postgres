//! Users, roles, Argon2id password hashing and the user store.
//!
//! The store can be in-memory or backed by a versioned JSON file. Mutations go
//! through a copy-on-write state so a failed disk write leaves memory
//! unchanged. Password hashes are never serialized to API responses or debug
//! output.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusty_crypto::{argon2id_hash, argon2id_verify, base64_decode, random_array};

use crate::atomic_file::write_atomically;
use crate::error::{Error, Result};
use crate::json::{self, Value};

/// Environment variable selecting the user file.
pub const USERS_ENV: &str = "PGADMIN_USERS";
/// Default user file, relative to the process working directory.
pub const DEFAULT_USERS_FILE: &str = "pgadmin-users.json";
/// Environment variable naming the bootstrap administrator.
pub const ADMIN_USER_ENV: &str = "PGADMIN_ADMIN_USER";
/// Environment variable holding the bootstrap administrator password.
pub const ADMIN_PASSWORD_ENV: &str = "PGADMIN_ADMIN_PASSWORD";
/// Current on-disk schema version.
pub const SCHEMA_VERSION: u64 = 1;

/// A user's authorization role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Full access, including user administration.
    Admin,
    /// Queries, profiles and cancellation.
    Operator,
    /// Read-only browsing and dashboards.
    Viewer,
}

impl Role {
    /// Wire/JSON representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Viewer => "viewer",
        }
    }

    /// Parses a role name, case-insensitively.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Self::Admin),
            "operator" => Some(Self::Operator),
            "viewer" => Some(Self::Viewer),
            _ => None,
        }
    }

    /// Whether this role satisfies `required`.
    pub fn allows(self, required: Self) -> bool {
        self.rank() >= required.rank()
    }

    fn rank(self) -> u8 {
        match self {
            Self::Admin => 2,
            Self::Operator => 1,
            Self::Viewer => 0,
        }
    }
}

/// Argon2id cost parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Config {
    /// Memory in kibibytes.
    pub memory_kib: u32,
    /// Number of passes.
    pub iterations: u32,
    /// Number of lanes.
    pub parallelism: u32,
    /// Tag length in bytes.
    pub output_len: usize,
}

impl Argon2Config {
    /// Low-cost parameters for unit tests. Not suitable for deployments.
    pub fn fast_for_tests() -> Self {
        Self {
            memory_kib: 64,
            iterations: 1,
            parallelism: 1,
            output_len: 32,
        }
    }
}

impl Default for Argon2Config {
    fn default() -> Self {
        Self {
            memory_kib: 19_456,
            iterations: 2,
            parallelism: 1,
            output_len: 32,
        }
    }
}

/// Argon2id hashing and verification.
#[derive(Clone)]
pub struct Argon2Hasher {
    config: Argon2Config,
    dummy: OnceLock<String>,
}

impl std::fmt::Debug for Argon2Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Argon2Hasher")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Argon2Hasher {
    /// Creates a hasher with the given cost parameters.
    pub fn new(config: Argon2Config) -> Self {
        Self {
            config,
            dummy: OnceLock::new(),
        }
    }

    /// The configured cost parameters.
    pub fn config(&self) -> Argon2Config {
        self.config
    }

    /// Hashes `password` with a fresh random salt.
    pub fn hash_password(&self, password: &str) -> Result<String> {
        let salt: [u8; 16] =
            random_array().map_err(|error| Error::internal(format!("no salt: {error}")))?;
        let config = self.config;
        argon2id_hash(
            password.as_bytes(),
            &salt,
            config.memory_kib,
            config.iterations,
            config.parallelism,
            config.output_len,
        )
        .map_err(|error| Error::internal(format!("password hashing failed: {error}")))
    }

    /// Verifies `password` against an encoded Argon2id hash.
    pub fn verify_password(&self, password: &str, encoded: &str) -> bool {
        argon2id_verify(encoded, password.as_bytes()).is_ok()
    }

    /// Whether `encoded` uses different parameters than this hasher.
    pub fn needs_rehash(&self, encoded: &str) -> bool {
        match encoded_parameters(encoded) {
            Some((memory, iterations, parallelism, tag_len)) => {
                memory != self.config.memory_kib
                    || iterations != self.config.iterations
                    || parallelism != self.config.parallelism
                    || tag_len != self.config.output_len
            }
            None => true,
        }
    }

    /// A hash used to equalize timing for unknown users.
    pub fn dummy_hash(&self) -> &str {
        self.dummy.get_or_init(|| {
            self.hash_password("dummy-password-for-timing")
                .unwrap_or_default()
        })
    }
}

impl Default for Argon2Hasher {
    fn default() -> Self {
        Self::new(Argon2Config::default())
    }
}

fn encoded_parameters(encoded: &str) -> Option<(u32, u32, u32, usize)> {
    let mut parts = encoded.split('$');
    if parts.next() != Some("") || parts.next() != Some("argon2id") {
        return None;
    }
    if parts.next() != Some("v=19") {
        return None;
    }
    let mut memory = None;
    let mut iterations = None;
    let mut parallelism = None;
    for pair in parts.next()?.split(',') {
        let (key, value) = pair.split_once('=')?;
        let value: u32 = value.parse().ok()?;
        match key {
            "m" => memory = Some(value),
            "t" => iterations = Some(value),
            "p" => parallelism = Some(value),
            _ => return None,
        }
    }
    let _salt = parts.next()?;
    let tag = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let tag_len = base64_decode(tag).ok()?.len();
    Some((memory?, iterations?, parallelism?, tag_len))
}

/// A stored user account.
#[derive(Clone)]
pub struct User {
    id: u64,
    name: String,
    password_hash: String,
    role: Role,
    enabled: bool,
    created_at: u64,
}

impl User {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        id: u64,
        name: String,
        password_hash: String,
        role: Role,
        enabled: bool,
        created_at: u64,
    ) -> Self {
        Self {
            id,
            name,
            password_hash,
            role,
            enabled,
            created_at,
        }
    }

    /// Numeric user id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// User name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Authorization role.
    pub fn role(&self) -> Role {
        self.role
    }

    /// Whether the account can log in.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Creation timestamp (Unix seconds).
    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    pub(crate) fn password_hash(&self) -> &str {
        &self.password_hash
    }

    /// Public JSON representation; never includes the password hash.
    pub fn to_json(&self) -> Value {
        Value::object([
            ("id", Value::from(self.id)),
            ("name", Value::from(self.name.as_str())),
            ("role", Value::from(self.role.as_str())),
            ("enabled", Value::from(self.enabled)),
            ("created_at", Value::from(self.created_at)),
        ])
    }
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("password_hash", &"<redacted>")
            .field("role", &self.role)
            .field("enabled", &self.enabled)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Input for creating a user.
#[derive(Clone)]
pub struct NewUser {
    /// User name.
    pub name: String,
    /// Plaintext password, hashed before storage.
    pub password: String,
    /// Authorization role.
    pub role: Role,
    /// Whether the account starts enabled.
    pub enabled: bool,
}

impl std::fmt::Debug for NewUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewUser")
            .field("name", &self.name)
            .field("password", &"<redacted>")
            .field("role", &self.role)
            .field("enabled", &self.enabled)
            .finish()
    }
}

#[derive(Clone)]
struct UserState {
    users: Vec<User>,
    generations: HashMap<u64, u64>,
    next_id: u64,
}

impl UserState {
    fn empty() -> Self {
        Self {
            users: Vec::new(),
            generations: HashMap::new(),
            next_id: 1,
        }
    }

    fn generation(&self, id: u64) -> u64 {
        self.generations.get(&id).copied().unwrap_or(0)
    }

    fn bump(&mut self, id: u64) {
        *self.generations.entry(id).or_insert(0) += 1;
    }
}

/// User account storage, in memory or backed by a JSON file.
pub struct UserStore {
    path: Option<PathBuf>,
    hasher: Argon2Hasher,
    state: Mutex<UserState>,
}

impl UserStore {
    /// Creates an in-memory store.
    pub fn in_memory(hasher: Argon2Hasher) -> Self {
        Self {
            path: None,
            hasher,
            state: Mutex::new(UserState::empty()),
        }
    }

    /// Opens a file-backed store, creating the file lazily.
    pub fn open(path: impl Into<PathBuf>, hasher: Argon2Hasher) -> Result<Self> {
        let path = path.into();
        let state = if path.exists() {
            load(&path)?
        } else {
            UserState::empty()
        };
        Ok(Self {
            path: Some(path),
            hasher,
            state: Mutex::new(state),
        })
    }

    /// Opens `PGADMIN_USERS` (or the default file) and bootstraps an
    /// administrator when the store is empty.
    pub fn from_env(hasher: Argon2Hasher) -> Result<Self> {
        let path = std::env::var(USERS_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_USERS_FILE));
        let store = Self::open(path, hasher)?;
        if store.list().is_empty() {
            let name = std::env::var(ADMIN_USER_ENV).unwrap_or_else(|_| "admin".to_owned());
            let password = std::env::var(ADMIN_PASSWORD_ENV).map_err(|_| {
                Error::internal("user store is empty and PGADMIN_ADMIN_PASSWORD is not set")
            })?;
            store.bootstrap_admin(&name, &password)?;
        }
        Ok(store)
    }

    /// Creates an administrator when the store is empty.
    ///
    /// Returns `None` when users already exist.
    pub fn bootstrap_admin(&self, name: &str, password: &str) -> Result<Option<User>> {
        if !self.list().is_empty() {
            return Ok(None);
        }
        self.create(NewUser {
            name: name.to_owned(),
            password: password.to_owned(),
            role: Role::Admin,
            enabled: true,
        })
        .map(Some)
    }

    /// Path of the backing file, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The password hasher used by this store.
    pub fn hasher(&self) -> &Argon2Hasher {
        &self.hasher
    }

    /// All users in creation order.
    pub fn list(&self) -> Vec<User> {
        self.lock().users.clone()
    }

    /// Looks up a user by id.
    pub fn get(&self, id: u64) -> Option<User> {
        self.lock().users.iter().find(|user| user.id == id).cloned()
    }

    /// Looks up a user by name, case-insensitively.
    pub fn find_by_name(&self, name: &str) -> Option<User> {
        self.lock()
            .users
            .iter()
            .find(|user| user.name.eq_ignore_ascii_case(name.trim()))
            .cloned()
    }

    /// Creates a user, hashing the password.
    pub fn create(&self, user: NewUser) -> Result<User> {
        let name = validate_name(&user.name)?;
        let password_hash = self.hasher.hash_password(&user.password)?;
        let created_at = unix_now();
        self.mutate(|state| {
            ensure_unique_name(&state.users, name, None)?;
            let stored = User::from_parts(
                state.next_id,
                name.to_owned(),
                password_hash,
                user.role,
                user.enabled,
                created_at,
            );
            state.next_id += 1;
            state.generations.insert(stored.id, 0);
            state.users.push(stored.clone());
            Ok(stored)
        })
    }

    /// Renames a user.
    pub fn rename(&self, id: u64, name: &str) -> Result<User> {
        let name = validate_name(name)?;
        self.mutate(|state| {
            ensure_unique_name(&state.users, name, Some(id))?;
            let user = state
                .users
                .iter_mut()
                .find(|user| user.id == id)
                .ok_or_else(|| Error::not_found("user not found"))?;
            user.name = name.to_owned();
            Ok(user.clone())
        })
    }

    /// Changes a role and invalidates the user's sessions.
    pub fn set_role(&self, id: u64, role: Role) -> Result<User> {
        self.mutate(|state| {
            let changed = {
                let user = state
                    .users
                    .iter_mut()
                    .find(|user| user.id == id)
                    .ok_or_else(|| Error::not_found("user not found"))?;
                if user.role == role {
                    false
                } else {
                    user.role = role;
                    true
                }
            };
            if changed {
                state.bump(id);
            }
            state
                .users
                .iter()
                .find(|user| user.id == id)
                .cloned()
                .ok_or_else(|| Error::not_found("user not found"))
        })
    }

    /// Enables or disables a user and invalidates their sessions.
    pub fn set_enabled(&self, id: u64, enabled: bool) -> Result<User> {
        self.mutate(|state| {
            let changed = {
                let user = state
                    .users
                    .iter_mut()
                    .find(|user| user.id == id)
                    .ok_or_else(|| Error::not_found("user not found"))?;
                if user.enabled == enabled {
                    false
                } else {
                    user.enabled = enabled;
                    true
                }
            };
            if changed {
                state.bump(id);
            }
            state
                .users
                .iter()
                .find(|user| user.id == id)
                .cloned()
                .ok_or_else(|| Error::not_found("user not found"))
        })
    }

    /// Sets a new password and invalidates the user's sessions.
    pub fn set_password(&self, id: u64, password: &str) -> Result<User> {
        let hash = self.hasher.hash_password(password)?;
        self.set_password_hash(id, &hash, true)
    }

    /// Stores an already-computed hash. `bump` controls session invalidation.
    pub fn set_password_hash(&self, id: u64, hash: &str, bump: bool) -> Result<User> {
        self.mutate(|state| {
            {
                let user = state
                    .users
                    .iter_mut()
                    .find(|user| user.id == id)
                    .ok_or_else(|| Error::not_found("user not found"))?;
                user.password_hash = hash.to_owned();
            }
            if bump {
                state.bump(id);
            }
            state
                .users
                .iter()
                .find(|user| user.id == id)
                .cloned()
                .ok_or_else(|| Error::not_found("user not found"))
        })
    }

    /// Deletes a user and their generation entry.
    pub fn delete(&self, id: u64) -> Result<bool> {
        self.mutate(|state| {
            let before = state.users.len();
            state.users.retain(|user| user.id != id);
            state.generations.remove(&id);
            Ok(state.users.len() != before)
        })
    }

    /// Session generation for a user. Changes invalidate old sessions.
    pub fn session_generation(&self, id: u64) -> u64 {
        self.lock().generation(id)
    }

    /// Number of enabled administrators.
    pub fn enabled_admin_count(&self) -> usize {
        self.lock()
            .users
            .iter()
            .filter(|user| user.enabled && user.role == Role::Admin)
            .count()
    }

    /// Verifies a password against an encoded hash.
    pub fn verify_password(&self, password: &str, encoded: &str) -> bool {
        self.hasher.verify_password(password, encoded)
    }

    /// Whether an encoded hash should be upgraded.
    pub fn needs_rehash(&self, encoded: &str) -> bool {
        self.hasher.needs_rehash(encoded)
    }

    /// A dummy hash for equalizing unknown-user timing.
    pub fn dummy_hash(&self) -> &str {
        self.hasher.dummy_hash()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, UserState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mutate<T>(&self, change: impl FnOnce(&mut UserState) -> Result<T>) -> Result<T> {
        let mut guard = self.lock();
        let mut candidate = guard.clone();
        let output = change(&mut candidate)?;
        if let Some(path) = &self.path {
            write_atomically(path, &serialize(&candidate), "user store")?;
        }
        *guard = candidate;
        Ok(output)
    }
}

impl std::fmt::Debug for UserStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserStore")
            .field("path", &self.path)
            .field("users", &self.lock().users.len())
            .finish_non_exhaustive()
    }
}

fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.len() > 128 {
        return Err(Error::bad_request(
            "name is required and must be at most 128 bytes",
        ));
    }
    Ok(name)
}

fn ensure_unique_name(users: &[User], name: &str, except: Option<u64>) -> Result<()> {
    let conflict = users
        .iter()
        .any(|user| Some(user.id) != except && user.name.eq_ignore_ascii_case(name));
    if conflict {
        return Err(Error::new(409, "a user with that name already exists"));
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

fn serialize(state: &UserState) -> Vec<u8> {
    let users = Value::array(state.users.iter().map(|user| {
        Value::object([
            ("id", Value::from(user.id)),
            ("name", Value::from(user.name.as_str())),
            ("password_hash", Value::from(user.password_hash.as_str())),
            ("role", Value::from(user.role.as_str())),
            ("enabled", Value::from(user.enabled)),
            ("created_at", Value::from(user.created_at)),
        ])
    }));
    let document = Value::object([
        ("version", Value::from(SCHEMA_VERSION)),
        ("next_id", Value::from(state.next_id)),
        ("users", users),
    ]);
    let mut bytes = document.to_json().into_bytes();
    bytes.push(b'\n');
    bytes
}

fn load(path: &Path) -> Result<UserState> {
    let text = std::fs::read_to_string(path)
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
    let entries = match document.get("users") {
        Some(Value::Array(entries)) => entries,
        _ => return Err(store_error(path, "missing users array")),
    };
    let mut state = UserState::empty();
    for (index, entry) in entries.iter().enumerate() {
        let user = parse_user(entry)
            .map_err(|reason| store_error(path, format!("user {index}: {reason}")))?;
        if state.users.iter().any(|existing| existing.id == user.id) {
            return Err(store_error(path, format!("duplicate user id {}", user.id)));
        }
        ensure_unique_name(&state.users, &user.name, None)
            .map_err(|error| store_error(path, error.message()))?;
        state.generations.insert(user.id, 0);
        state.users.push(user);
    }
    let highest = state.users.iter().map(|user| user.id).max().unwrap_or(0);
    state.next_id = document
        .get("next_id")
        .and_then(Value::as_u64)
        .unwrap_or(highest + 1)
        .max(highest + 1);
    Ok(state)
}

fn parse_user(value: &Value) -> std::result::Result<User, String> {
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| "id must be a positive integer".to_owned())?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| "name must be a non-empty string".to_owned())?;
    let password_hash = value
        .get("password_hash")
        .and_then(Value::as_str)
        .filter(|hash| hash.starts_with("$argon2id$"))
        .ok_or_else(|| "password_hash must be an Argon2id encoding".to_owned())?;
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .ok_or_else(|| "role must be admin, operator or viewer".to_owned())?;
    let enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "enabled must be a boolean".to_owned())?;
    let created_at = value
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| "created_at must be an integer".to_owned())?;
    Ok(User::from_parts(
        id,
        name.to_owned(),
        password_hash.to_owned(),
        role,
        enabled,
        created_at,
    ))
}

fn store_error(path: &Path, message: impl std::fmt::Display) -> Error {
    Error::internal(format!("user store {}: {message}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("pgadmin-users-{}", crate::random::token(8)));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hasher() -> Argon2Hasher {
        Argon2Hasher::new(Argon2Config::fast_for_tests())
    }

    fn new_user(name: &str, password: &str, role: Role) -> NewUser {
        NewUser {
            name: name.to_owned(),
            password: password.to_owned(),
            role,
            enabled: true,
        }
    }

    #[test]
    fn roles_parse_and_order() {
        assert_eq!(Role::parse("ADMIN"), Some(Role::Admin));
        assert_eq!(Role::parse("Operator"), Some(Role::Operator));
        assert_eq!(Role::parse("viewer"), Some(Role::Viewer));
        assert_eq!(Role::parse("root"), None);
        assert!(Role::Admin.allows(Role::Admin));
        assert!(Role::Admin.allows(Role::Operator));
        assert!(Role::Operator.allows(Role::Viewer));
        assert!(!Role::Viewer.allows(Role::Operator));
    }

    #[test]
    fn user_json_and_debug_hide_the_hash() {
        let store = UserStore::in_memory(hasher());
        let user = store
            .create(new_user("alice", "supersecret", Role::Operator))
            .expect("user");
        let json = user.to_json().to_json();
        assert!(!json.contains("password_hash"));
        assert!(!json.contains("$argon2id$"));
        assert!(!json.contains("supersecret"));
        let debug = format!("{user:?}");
        assert!(!debug.contains("$argon2id$"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn file_store_roundtrips_across_restart() {
        let dir = TempDir::new();
        let path = dir.path().join("users.json");
        let store = UserStore::open(&path, hasher()).expect("open");
        let created = store
            .create(new_user("alice", "supersecret", Role::Operator))
            .expect("create");
        drop(store);

        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("$argon2id$"));
        assert!(!text.contains("supersecret"));

        let reopened = UserStore::open(&path, hasher()).expect("reopen");
        let loaded = reopened.get(created.id()).expect("loaded");
        assert_eq!(loaded.name(), "alice");
        assert_eq!(loaded.role(), Role::Operator);
        assert!(reopened.verify_password("supersecret", loaded.password_hash()));
        assert!(!reopened.verify_password("wrong", loaded.password_hash()));
    }

    #[test]
    fn corrupt_user_file_returns_a_clear_error() {
        let dir = TempDir::new();
        let path = dir.path().join("users.json");
        std::fs::write(&path, b"{ not json").expect("write");
        let error = UserStore::open(&path, hasher()).expect_err("corrupt");
        assert!(
            error.message().contains("invalid JSON"),
            "{}",
            error.message()
        );
        std::fs::write(&path, br#"{"version":99,"users":[]}"#).expect("write");
        let error = UserStore::open(&path, hasher()).expect_err("version");
        assert!(error.message().contains("unsupported schema version"));
    }

    #[test]
    fn needs_rehash_tracks_parameters() {
        let fast = hasher();
        let encoded = fast.hash_password("pw").expect("hash");
        assert!(!fast.needs_rehash(&encoded));
        let stronger = Argon2Hasher::new(Argon2Config {
            memory_kib: 32,
            iterations: 2,
            parallelism: 1,
            output_len: 32,
        });
        assert!(stronger.needs_rehash(&encoded));
        assert!(fast.needs_rehash("not-a-hash"));
    }

    #[test]
    fn dummy_hash_is_stable_and_encoded() {
        let hasher = hasher();
        assert_eq!(hasher.dummy_hash(), hasher.dummy_hash());
        assert!(hasher.dummy_hash().starts_with("$argon2id$"));
    }

    #[test]
    fn bootstrap_admin_persists_to_file() {
        let dir = TempDir::new();
        let path = dir.path().join("users.json");
        let store = UserStore::open(&path, hasher()).expect("open");
        let admin = store
            .bootstrap_admin("root", "pw")
            .expect("bootstrap")
            .expect("created");
        assert_eq!(admin.role(), Role::Admin);
        assert!(
            store
                .bootstrap_admin("other", "pw")
                .expect("second")
                .is_none()
        );
        drop(store);

        let reopened = UserStore::open(&path, hasher()).expect("reopen");
        let loaded = reopened.find_by_name("root").expect("root");
        assert_eq!(loaded.role(), Role::Admin);
        assert!(reopened.verify_password("pw", loaded.password_hash()));
    }
}
