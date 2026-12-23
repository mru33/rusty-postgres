//! Connection profiles and the [`ProfileStore`] abstraction.
//!
//! Profiles are kept in memory. Passwords are passed through a
//! [`SecretCipher`] before being stored; [`crate::cipher::AeadCipher`] is the
//! authenticated implementation. A profile's password is never part of its
//! JSON representation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::json::Value;

/// Seals and opens secrets stored in a profile.
pub trait SecretCipher: Send + Sync {
    /// Seals a plaintext secret for storage.
    fn seal(&self, plaintext: &str) -> Result<String>;
    /// Opens a sealed secret.
    fn open(&self, sealed: &str) -> Result<String>;
    /// Checks that a sealed value is well formed without decrypting it.
    fn validate(&self, sealed: &str) -> Result<()> {
        self.open(sealed).map(|_| ())
    }
}

/// A stored connection profile.
///
/// The password is deliberately absent from every accessor that could end up
/// in an API response, and `Debug` redacts it.
#[derive(Clone)]
pub struct ConnectionProfile {
    id: u64,
    name: String,
    host: String,
    port: u16,
    user: String,
    database: String,
    sealed_password: Option<String>,
    read_only: bool,
    owner_id: u64,
}

impl ConnectionProfile {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        id: u64,
        name: String,
        host: String,
        port: u16,
        user: String,
        database: String,
        sealed_password: Option<String>,
        read_only: bool,
        owner_id: u64,
    ) -> Self {
        Self {
            id,
            name,
            host,
            port,
            user,
            database,
            sealed_password,
            read_only,
            owner_id,
        }
    }

    /// Numeric profile id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Display name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Database host.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Database port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Database user.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Database name.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Whether a password is stored for this profile.
    pub fn has_password(&self) -> bool {
        self.sealed_password.is_some()
    }

    /// Whether queries for this profile are restricted to read-only
    /// statements.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Id of the user who owns this profile. `0` means unowned legacy data.
    pub fn owner_id(&self) -> u64 {
        self.owner_id
    }

    /// Returns the sealed (ciphertext) password, if any.
    ///
    /// This is intentionally not the plaintext: callers that need it must hold
    /// the [`SecretCipher`] used by the store.
    pub fn sealed_password(&self) -> Option<&str> {
        self.sealed_password.as_deref()
    }

    /// Opens the stored password with `cipher`.
    ///
    /// The plaintext is returned to the caller and is never included in JSON
    /// or debug output.
    pub fn reveal_password(&self, cipher: &dyn SecretCipher) -> Result<Option<String>> {
        match &self.sealed_password {
            Some(sealed) => cipher.open(sealed).map(Some),
            None => Ok(None),
        }
    }

    /// Returns the public JSON representation of this profile. The password is
    /// never included, only a `has_password` boolean.
    pub fn to_json(&self) -> Value {
        Value::object([
            ("id", Value::from(self.id)),
            ("name", Value::from(self.name.as_str())),
            ("host", Value::from(self.host.as_str())),
            ("port", Value::from(u64::from(self.port))),
            ("user", Value::from(self.user.as_str())),
            ("database", Value::from(self.database.as_str())),
            ("has_password", Value::from(self.sealed_password.is_some())),
            ("read_only", Value::from(self.read_only)),
            ("owner_id", Value::from(self.owner_id)),
        ])
    }
}

impl std::fmt::Debug for ConnectionProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("has_password", &self.sealed_password.is_some())
            .field("read_only", &self.read_only)
            .field("owner_id", &self.owner_id)
            .finish()
    }
}

/// Input for creating a connection profile.
#[derive(Clone)]
pub struct NewProfile {
    /// Display name.
    pub name: String,
    /// Database host.
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database user.
    pub user: String,
    /// Database name.
    pub database: String,
    /// Optional plaintext password, sealed before storage.
    pub password: Option<String>,
    /// Whether to restrict this profile to read-only statements.
    pub read_only: bool,
    /// Id of the user who owns the profile.
    pub owner_id: u64,
}

impl Default for NewProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            port: 5432,
            user: String::new(),
            database: String::new(),
            password: None,
            read_only: true,
            owner_id: 0,
        }
    }
}

impl std::fmt::Debug for NewProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewProfile")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("has_password", &self.password.is_some())
            .field("read_only", &self.read_only)
            .field("owner_id", &self.owner_id)
            .finish()
    }
}

impl NewProfile {
    /// Validates required fields and the port range.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err(Error::bad_request(
                "name is required and must be at most 128 bytes",
            ));
        }
        if self.host.trim().is_empty() || self.host.len() > 255 {
            return Err(Error::bad_request(
                "host is required and must be at most 255 bytes",
            ));
        }
        if self.port == 0 {
            return Err(Error::bad_request("port must be between 1 and 65535"));
        }
        if self.user.trim().is_empty() || self.user.len() > 128 {
            return Err(Error::bad_request(
                "user is required and must be at most 128 bytes",
            ));
        }
        if self.database.trim().is_empty() || self.database.len() > 128 {
            return Err(Error::bad_request(
                "database is required and must be at most 128 bytes",
            ));
        }
        if let Some(password) = &self.password
            && password.len() > 4096
        {
            return Err(Error::bad_request("password is too long"));
        }
        Ok(())
    }
}

/// Stores connection profiles.
pub trait ProfileStore: Send + Sync {
    /// Lists all profiles in creation order.
    fn list(&self) -> Vec<ConnectionProfile>;
    /// Looks up one profile by id.
    fn get(&self, id: u64) -> Option<ConnectionProfile>;
    /// Validates, seals and stores a new profile.
    fn create(&self, profile: NewProfile) -> Result<ConnectionProfile>;
    /// Replaces an existing profile.
    ///
    /// A `password` of `None` keeps the stored password, `Some("")` clears it
    /// and a non-empty value replaces it.
    fn update(&self, id: u64, profile: NewProfile) -> Result<ConnectionProfile>;
    /// Deletes a profile, returning whether it existed.
    fn delete(&self, id: u64) -> Result<bool>;
}

/// In-memory [`ProfileStore`] implementation.
pub struct InMemoryProfileStore {
    profiles: Mutex<Vec<ConnectionProfile>>,
    next_id: AtomicU64,
    cipher: Arc<dyn SecretCipher>,
}

impl InMemoryProfileStore {
    /// Creates a store that seals passwords with `cipher`.
    pub fn new(cipher: Arc<dyn SecretCipher>) -> Self {
        Self {
            profiles: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            cipher,
        }
    }

    /// Returns the cipher used by this store.
    pub fn cipher(&self) -> &Arc<dyn SecretCipher> {
        &self.cipher
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ConnectionProfile>> {
        self.profiles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl std::fmt::Debug for InMemoryProfileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryProfileStore")
            .field("count", &self.lock().len())
            .finish_non_exhaustive()
    }
}

impl Default for InMemoryProfileStore {
    fn default() -> Self {
        Self::new(Arc::new(crate::cipher::AeadCipher::from_env()))
    }
}

impl ProfileStore for InMemoryProfileStore {
    fn list(&self) -> Vec<ConnectionProfile> {
        self.lock().clone()
    }

    fn get(&self, id: u64) -> Option<ConnectionProfile> {
        self.lock().iter().find(|profile| profile.id == id).cloned()
    }

    fn create(&self, profile: NewProfile) -> Result<ConnectionProfile> {
        profile.validate()?;
        let mut guard = self.lock();
        ensure_unique_name(&guard, profile.name.trim(), None)?;
        let sealed_password = match &profile.password {
            Some(password) if !password.is_empty() => Some(self.cipher.seal(password)?),
            _ => None,
        };
        let stored = ConnectionProfile {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            name: profile.name.trim().to_owned(),
            host: profile.host.trim().to_owned(),
            port: profile.port,
            user: profile.user.trim().to_owned(),
            database: profile.database.trim().to_owned(),
            sealed_password,
            read_only: profile.read_only,
            owner_id: profile.owner_id,
        };
        guard.push(stored.clone());
        Ok(stored)
    }

    fn update(&self, id: u64, profile: NewProfile) -> Result<ConnectionProfile> {
        profile.validate()?;
        let mut guard = self.lock();
        ensure_unique_name(&guard, profile.name.trim(), Some(id))?;
        let index = guard
            .iter()
            .position(|existing| existing.id == id)
            .ok_or_else(|| Error::not_found("server profile not found"))?;
        let sealed_password = seal_update(&self.cipher, &profile, &guard[index])?;
        let updated = ConnectionProfile {
            id,
            name: profile.name.trim().to_owned(),
            host: profile.host.trim().to_owned(),
            port: profile.port,
            user: profile.user.trim().to_owned(),
            database: profile.database.trim().to_owned(),
            sealed_password,
            read_only: profile.read_only,
            owner_id: profile.owner_id,
        };
        guard[index] = updated.clone();
        Ok(updated)
    }

    fn delete(&self, id: u64) -> Result<bool> {
        let mut guard = self.lock();
        let before = guard.len();
        guard.retain(|profile| profile.id != id);
        Ok(guard.len() != before)
    }
}

pub(crate) fn ensure_unique_name(
    profiles: &[ConnectionProfile],
    name: &str,
    except_id: Option<u64>,
) -> Result<()> {
    let conflict = profiles
        .iter()
        .any(|profile| Some(profile.id) != except_id && profile.name.eq_ignore_ascii_case(name));
    if conflict {
        return Err(Error::new(
            409,
            "a connection profile with that name already exists",
        ));
    }
    Ok(())
}

pub(crate) fn seal_update(
    cipher: &Arc<dyn SecretCipher>,
    input: &NewProfile,
    existing: &ConnectionProfile,
) -> Result<Option<String>> {
    match &input.password {
        None => Ok(existing.sealed_password.clone()),
        Some(password) if password.is_empty() => Ok(None),
        Some(password) => cipher.seal(password).map(Some),
    }
}
