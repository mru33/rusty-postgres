//! The catalog snapshot persisted in `global/`.
//!
//! This file is transitional: the current server reads it at startup, while
//! the durable [`rusty_catalog::CatalogStore`] below `base/1` is the
//! authoritative catalog. `initdb` writes both from the same catalog state.
//!
//! The snapshot is Rusty PostgreSQL's own format. It starts with an 8-byte
//! magic, a 32-bit format version and a 64-bit payload length, followed by the
//! payload and a trailing CRC32C that covers everything before it. The server
//! can therefore reject a truncated or damaged file before interpreting any
//! field.

use std::fs;
use std::path::{Path, PathBuf};

use rusty_catalog::Catalog;
use rusty_storage::crc32c;

use crate::error::InitdbError;

/// The magic that starts every catalog snapshot.
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"RUSTYCAT";
/// Version of the snapshot's binary layout.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
/// Version of the catalog definitions stored inside the snapshot.
pub const CATALOG_FORMAT_VERSION: u32 = 1;
/// File name of the snapshot inside `global/`.
pub const SNAPSHOT_FILE: &str = "catalog.snapshot";

const HEADER_LEN: usize = 8 + 4 + 8;
const CHECKSUM_LEN: usize = 4;

/// A database entry copied out of the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseRecord {
    /// Database OID.
    pub oid: u32,
    /// Database name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
    /// Server encoding code.
    pub encoding: u32,
    /// Whether new connections are allowed.
    pub allow_connections: bool,
    /// Whether the database is a template.
    pub is_template: bool,
}

/// A role entry copied out of the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleRecord {
    /// Role OID.
    pub oid: u32,
    /// Role name.
    pub name: String,
    /// Bypasses every permission check.
    pub superuser: bool,
    /// Inherits privileges of granted roles.
    pub inherit: bool,
    /// May create roles.
    pub create_role: bool,
    /// May create databases.
    pub create_db: bool,
    /// May log in.
    pub login: bool,
    /// May initiate replication.
    pub replication: bool,
    /// Bypasses row-level security.
    pub bypass_rls: bool,
    /// Connection limit, `-1` for unlimited.
    pub connection_limit: i32,
}

/// A namespace entry copied out of the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceRecord {
    /// Namespace OID.
    pub oid: u32,
    /// Namespace name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
}

/// A role's stored password verifier.
///
/// The catalog's [`rusty_catalog::RoleEntry`] intentionally holds no
/// credentials, so the snapshot carries them in a section of its own, keyed by
/// role name, mirroring `pg_authid.rolpassword`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialRecord {
    /// The role the verifier belongs to.
    pub role: String,
    /// A `SCRAM-SHA-256$...` verifier.
    pub verifier: String,
}

/// The catalog state written to `global/catalog.snapshot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogSnapshot {
    /// Identifier shared with `pg_control`.
    pub system_identifier: u64,
    /// Version of the catalog definitions, [`CATALOG_FORMAT_VERSION`].
    pub catalog_version: u32,
    /// Server encoding code.
    pub encoding: u32,
    /// Database entries, including `template0`, `template1` and `postgres`.
    pub databases: Vec<DatabaseRecord>,
    /// Role entries.
    pub roles: Vec<RoleRecord>,
    /// Namespace entries.
    pub namespaces: Vec<NamespaceRecord>,
    /// Stored password verifiers.
    pub credentials: Vec<CredentialRecord>,
}

impl CatalogSnapshot {
    /// Copies the bootstrap catalog into a snapshot.
    ///
    /// `credentials` carries verifiers that the catalog entry types do not
    /// store; pass an empty vector when no password was supplied.
    pub fn from_catalog(
        catalog: &Catalog,
        system_identifier: u64,
        credentials: Vec<CredentialRecord>,
    ) -> Self {
        let databases = catalog
            .databases()
            .map(|entry| DatabaseRecord {
                oid: entry.oid.value(),
                name: entry.name.clone(),
                owner: entry.owner.value(),
                encoding: entry.encoding,
                allow_connections: entry.allow_connections,
                is_template: entry.is_template,
            })
            .collect();
        let roles = catalog
            .roles()
            .map(|entry| RoleRecord {
                oid: entry.oid.value(),
                name: entry.name.clone(),
                superuser: entry.superuser,
                inherit: entry.inherit,
                create_role: entry.create_role,
                create_db: entry.create_db,
                login: entry.login,
                replication: entry.replication,
                bypass_rls: entry.bypass_rls,
                connection_limit: entry.connection_limit,
            })
            .collect();
        let namespaces = catalog
            .namespaces()
            .map(|entry| NamespaceRecord {
                oid: entry.oid.value(),
                name: entry.name.clone(),
                owner: entry.owner.value(),
            })
            .collect();
        Self {
            system_identifier,
            catalog_version: CATALOG_FORMAT_VERSION,
            encoding: rusty_catalog::ENCODING_UTF8,
            databases,
            roles,
            namespaces,
            credentials,
        }
    }

    /// Serializes the snapshot, appending its CRC32C.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        put_u64(&mut payload, self.system_identifier);
        put_u32(&mut payload, self.catalog_version);
        put_u32(&mut payload, self.encoding);
        put_u32(&mut payload, self.databases.len() as u32);
        for database in &self.databases {
            put_u32(&mut payload, database.oid);
            put_str(&mut payload, &database.name);
            put_u32(&mut payload, database.owner);
            put_u32(&mut payload, database.encoding);
            put_bool(&mut payload, database.allow_connections);
            put_bool(&mut payload, database.is_template);
        }
        put_u32(&mut payload, self.roles.len() as u32);
        for role in &self.roles {
            put_u32(&mut payload, role.oid);
            put_str(&mut payload, &role.name);
            let flags = u8::from(role.superuser)
                | (u8::from(role.inherit) << 1)
                | (u8::from(role.create_role) << 2)
                | (u8::from(role.create_db) << 3)
                | (u8::from(role.login) << 4)
                | (u8::from(role.replication) << 5)
                | (u8::from(role.bypass_rls) << 6);
            payload.push(flags);
            put_i32(&mut payload, role.connection_limit);
        }
        put_u32(&mut payload, self.namespaces.len() as u32);
        for namespace in &self.namespaces {
            put_u32(&mut payload, namespace.oid);
            put_str(&mut payload, &namespace.name);
            put_u32(&mut payload, namespace.owner);
        }
        put_u32(&mut payload, self.credentials.len() as u32);
        for credential in &self.credentials {
            put_str(&mut payload, &credential.role);
            put_str(&mut payload, &credential.verifier);
        }

        let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len() + CHECKSUM_LEN);
        bytes.extend_from_slice(&SNAPSHOT_MAGIC);
        put_u32(&mut bytes, SNAPSHOT_FORMAT_VERSION);
        put_u64(&mut bytes, payload.len() as u64);
        bytes.extend_from_slice(&payload);
        let checksum = crc32c(&bytes);
        put_u32(&mut bytes, checksum);
        bytes
    }

    /// Parses and validates a snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`InitdbError::Snapshot`] when the input is truncated, has a
    /// wrong magic or version, carries trailing bytes, or fails its checksum.
    pub fn decode(bytes: &[u8]) -> Result<Self, InitdbError> {
        if bytes.len() < HEADER_LEN + CHECKSUM_LEN {
            return Err(snapshot_error("file is truncated"));
        }
        if bytes[..8] != SNAPSHOT_MAGIC {
            return Err(snapshot_error("magic does not match"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("four-byte slice"));
        if version != SNAPSHOT_FORMAT_VERSION {
            return Err(snapshot_error(format!(
                "format version {version} is not {SNAPSHOT_FORMAT_VERSION}"
            )));
        }
        let payload_len = u64::from_le_bytes(bytes[12..20].try_into().expect("eight-byte slice"));
        let payload_len = usize::try_from(payload_len)
            .map_err(|_| snapshot_error("payload length does not fit in memory"))?;
        let expected = HEADER_LEN
            .checked_add(payload_len)
            .and_then(|len| len.checked_add(CHECKSUM_LEN))
            .ok_or_else(|| snapshot_error("payload length overflows"))?;
        if bytes.len() != expected {
            return Err(snapshot_error(format!(
                "expected {expected} bytes but found {}",
                bytes.len()
            )));
        }
        let stored = u32::from_le_bytes(
            bytes[expected - CHECKSUM_LEN..]
                .try_into()
                .expect("four-byte slice"),
        );
        let actual = crc32c(&bytes[..expected - CHECKSUM_LEN]);
        if stored != actual {
            return Err(snapshot_error(format!(
                "checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
            )));
        }
        let mut reader = Reader {
            bytes: &bytes[HEADER_LEN..HEADER_LEN + payload_len],
            position: 0,
        };
        let system_identifier = reader.u64()?;
        let catalog_version = reader.u32()?;
        let encoding = reader.u32()?;
        let database_count = reader.u32()?;
        let mut databases = Vec::with_capacity(database_count as usize);
        for _ in 0..database_count {
            databases.push(DatabaseRecord {
                oid: reader.u32()?,
                name: reader.string()?,
                owner: reader.u32()?,
                encoding: reader.u32()?,
                allow_connections: reader.bool()?,
                is_template: reader.bool()?,
            });
        }
        let role_count = reader.u32()?;
        let mut roles = Vec::with_capacity(role_count as usize);
        for _ in 0..role_count {
            let oid = reader.u32()?;
            let name = reader.string()?;
            let flags = reader.u8()?;
            roles.push(RoleRecord {
                oid,
                name,
                superuser: flags & 0b0000_0001 != 0,
                inherit: flags & 0b0000_0010 != 0,
                create_role: flags & 0b0000_0100 != 0,
                create_db: flags & 0b0000_1000 != 0,
                login: flags & 0b0001_0000 != 0,
                replication: flags & 0b0010_0000 != 0,
                bypass_rls: flags & 0b0100_0000 != 0,
                connection_limit: reader.i32()?,
            });
        }
        let namespace_count = reader.u32()?;
        let mut namespaces = Vec::with_capacity(namespace_count as usize);
        for _ in 0..namespace_count {
            namespaces.push(NamespaceRecord {
                oid: reader.u32()?,
                name: reader.string()?,
                owner: reader.u32()?,
            });
        }
        let credential_count = reader.u32()?;
        let mut credentials = Vec::with_capacity(credential_count as usize);
        for _ in 0..credential_count {
            credentials.push(CredentialRecord {
                role: reader.string()?,
                verifier: reader.string()?,
            });
        }
        if reader.position != reader.bytes.len() {
            return Err(snapshot_error("payload has trailing bytes"));
        }
        Ok(Self {
            system_identifier,
            catalog_version,
            encoding,
            databases,
            roles,
            namespaces,
            credentials,
        })
    }
}

/// The snapshot path for a data directory.
pub fn path_in(pgdata: &Path) -> PathBuf {
    pgdata.join("global").join(SNAPSHOT_FILE)
}

/// Writes a snapshot, creating its parent directory.
pub fn write_snapshot(path: &Path, snapshot: &CatalogSnapshot) -> Result<(), InitdbError> {
    write_snapshot_with_sync(path, snapshot, true)
}

/// Writes a snapshot, optionally fsyncing it.
pub fn write_snapshot_with_sync(
    path: &Path,
    snapshot: &CatalogSnapshot,
    sync: bool,
) -> Result<(), InitdbError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| InitdbError::io(parent, error))?;
    }
    crate::layout::write_file_with_sync(path, &snapshot.encode(), sync)
}

/// Reads and validates a snapshot.
pub fn read_snapshot(path: &Path) -> Result<CatalogSnapshot, InitdbError> {
    let bytes = fs::read(path).map_err(|error| InitdbError::io(path, error))?;
    CatalogSnapshot::decode(&bytes)
}

fn snapshot_error(reason: impl Into<String>) -> InitdbError {
    InitdbError::Snapshot(reason.into())
}

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(buffer: &mut Vec<u8>, value: u64) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_i32(buffer: &mut Vec<u8>, value: i32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_bool(buffer: &mut Vec<u8>, value: bool) {
    buffer.push(u8::from(value));
}

fn put_str(buffer: &mut Vec<u8>, value: &str) {
    put_u32(buffer, value.len() as u32);
    buffer.extend_from_slice(value.as_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Result<&[u8], InitdbError> {
        let end = self
            .position
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| snapshot_error("payload is truncated"))?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, InitdbError> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, InitdbError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(snapshot_error(format!("invalid boolean {other}"))),
        }
    }

    fn u32(&mut self) -> Result<u32, InitdbError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four-byte slice"),
        ))
    }

    fn u64(&mut self) -> Result<u64, InitdbError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight-byte slice"),
        ))
    }

    fn i32(&mut self) -> Result<i32, InitdbError> {
        Ok(i32::from_le_bytes(
            self.take(4)?.try_into().expect("four-byte slice"),
        ))
    }

    fn string(&mut self) -> Result<String, InitdbError> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| snapshot_error("string is not valid UTF-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CATALOG_FORMAT_VERSION, CatalogSnapshot, CredentialRecord, DatabaseRecord, NamespaceRecord,
        RoleRecord, SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC,
    };
    use crate::error::InitdbError;

    fn sample() -> CatalogSnapshot {
        CatalogSnapshot {
            system_identifier: 0x0123_4567_89AB_CDEF,
            catalog_version: CATALOG_FORMAT_VERSION,
            encoding: rusty_catalog::ENCODING_UTF8,
            databases: vec![
                DatabaseRecord {
                    oid: 1,
                    name: "template1".to_owned(),
                    owner: 10,
                    encoding: rusty_catalog::ENCODING_UTF8,
                    allow_connections: true,
                    is_template: true,
                },
                DatabaseRecord {
                    oid: 5,
                    name: "postgres".to_owned(),
                    owner: 10,
                    encoding: rusty_catalog::ENCODING_UTF8,
                    allow_connections: true,
                    is_template: false,
                },
            ],
            roles: vec![RoleRecord {
                oid: 10,
                name: "postgres".to_owned(),
                superuser: true,
                inherit: true,
                create_role: true,
                create_db: true,
                login: true,
                replication: false,
                bypass_rls: false,
                connection_limit: -1,
            }],
            namespaces: vec![NamespaceRecord {
                oid: 11,
                name: "pg_catalog".to_owned(),
                owner: 10,
            }],
            credentials: vec![CredentialRecord {
                role: "postgres".to_owned(),
                verifier: "SCRAM-SHA-256$4096:c2FsdA==$c3RvcmVk:c2VydmVy".to_owned(),
            }],
        }
    }

    #[test]
    fn encoded_snapshot_starts_with_the_magic_and_version() {
        let bytes = sample().encode();
        assert_eq!(&bytes[..8], &SNAPSHOT_MAGIC);
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            SNAPSHOT_FORMAT_VERSION
        );
    }

    #[test]
    fn snapshot_roundtrips() {
        let snapshot = sample();
        let decoded = CatalogSnapshot::decode(&snapshot.encode()).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn corruption_is_detected() {
        let mut bytes = sample().encode();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        let err = CatalogSnapshot::decode(&bytes).unwrap_err();
        assert!(matches!(err, InitdbError::Snapshot(_)));
    }

    #[test]
    fn a_wrong_magic_is_rejected() {
        let mut bytes = sample().encode();
        bytes[0] ^= 0xFF;
        assert!(CatalogSnapshot::decode(&bytes).is_err());
    }

    #[test]
    fn truncation_is_rejected() {
        let bytes = sample().encode();
        assert!(CatalogSnapshot::decode(&bytes[..bytes.len() - 1]).is_err());
        assert!(CatalogSnapshot::decode(&[]).is_err());
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = sample().encode();
        bytes.push(0);
        assert!(CatalogSnapshot::decode(&bytes).is_err());
    }

    #[test]
    fn an_unknown_format_version_is_rejected() {
        let mut bytes = sample().encode();
        bytes[8..12].copy_from_slice(&(SNAPSHOT_FORMAT_VERSION + 1).to_le_bytes());
        assert!(CatalogSnapshot::decode(&bytes).is_err());
    }
}
