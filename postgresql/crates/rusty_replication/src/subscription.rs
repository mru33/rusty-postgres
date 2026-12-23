//! Subscription catalog.
//!
//! A subscription records how a logical subscriber connects to its publisher:
//! the connection string, the publications it follows, the replication slot,
//! whether it is enabled and an optional origin filter.  The whole catalog is
//! one small CRC-checked file replaced atomically, so a crash leaves either
//! the old or the new catalog on disk.
//!
//! [`SubscriptionCatalog::create_subscription`] and
//! [`SubscriptionCatalog::alter_subscription_refresh`] are the local stubs
//! behind `CREATE SUBSCRIPTION` and `ALTER SUBSCRIPTION ... REFRESH
//! PUBLICATION`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::ReplicationError;

/// Longest accepted subscription or publication name.
pub const MAX_SUBSCRIPTION_NAME_LEN: usize = 63;

/// Longest accepted connection string.
pub const MAX_CONNINFO_LEN: usize = 64 * 1024;

const CATALOG_MAGIC: [u8; 8] = *b"RPSUB001";
const CATALOG_VERSION: u32 = 1;
const CATALOG_FILE: &str = "subscriptions";
const MAX_PUBLICATIONS: usize = 1024;
const MAX_ORIGIN_LEN: usize = 255;

/// One subscription definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    /// Subscription name.
    pub name: String,
    /// Connection string used to reach the publisher.
    pub conninfo: String,
    /// Publications followed by the subscription.
    pub publications: Vec<String>,
    /// Replication slot on the publisher.
    pub slot_name: String,
    /// Whether the subscription is currently active.
    pub enabled: bool,
    /// Optional origin filter (`any`, `none`, or an origin name).
    pub origin: Option<String>,
}

impl Subscription {
    /// Creates an enabled subscription.
    pub fn new(
        name: impl Into<String>,
        conninfo: impl Into<String>,
        publications: Vec<String>,
        slot_name: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            conninfo: conninfo.into(),
            publications,
            slot_name: slot_name.into(),
            enabled: true,
            origin: None,
        }
    }

    /// Sets the origin filter.
    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    fn encode(&self, out: &mut Vec<u8>) -> Result<(), ReplicationError> {
        if self.name.is_empty() || self.name.len() > MAX_SUBSCRIPTION_NAME_LEN {
            return Err(ReplicationError::InvalidName(self.name.clone()));
        }
        if self.conninfo.len() > MAX_CONNINFO_LEN {
            return Err(ReplicationError::Config(
                "connection string is too long".to_owned(),
            ));
        }
        if self.publications.len() > MAX_PUBLICATIONS {
            return Err(ReplicationError::Config(
                "too many publications in subscription".to_owned(),
            ));
        }
        put_str(out, &self.name)?;
        put_str(out, &self.conninfo)?;
        out.extend_from_slice(&(self.publications.len() as u16).to_le_bytes());
        for publication in &self.publications {
            put_str(out, publication)?;
        }
        put_str(out, &self.slot_name)?;
        out.push(u8::from(self.enabled));
        match &self.origin {
            None => out.push(0),
            Some(origin) => {
                if origin.len() > MAX_ORIGIN_LEN {
                    return Err(ReplicationError::Config(
                        "origin name is too long".to_owned(),
                    ));
                }
                out.push(1);
                put_str(out, origin)?;
            }
        }
        Ok(())
    }

    fn decode(cursor: &mut Cursor<'_>) -> Result<Self, ReplicationError> {
        let name = cursor.string(MAX_SUBSCRIPTION_NAME_LEN)?;
        if name.is_empty() {
            return Err(ReplicationError::corrupt("empty subscription name"));
        }
        let conninfo = cursor.string(MAX_CONNINFO_LEN)?;
        let count = cursor.u16()? as usize;
        if count > MAX_PUBLICATIONS {
            return Err(ReplicationError::corrupt(
                "too many subscription publications",
            ));
        }
        let mut publications = Vec::with_capacity(count);
        for _ in 0..count {
            publications.push(cursor.string(MAX_SUBSCRIPTION_NAME_LEN)?);
        }
        let slot_name = cursor.string(MAX_SUBSCRIPTION_NAME_LEN)?;
        let enabled = match cursor.u8()? {
            0 => false,
            1 => true,
            _ => return Err(ReplicationError::corrupt("invalid enabled flag")),
        };
        let origin = match cursor.u8()? {
            0 => None,
            1 => Some(cursor.string(MAX_ORIGIN_LEN)?),
            _ => return Err(ReplicationError::corrupt("invalid origin presence flag")),
        };
        Ok(Self {
            name,
            conninfo,
            publications,
            slot_name,
            enabled,
            origin,
        })
    }
}

fn put_str(out: &mut Vec<u8>, value: &str) -> Result<(), ReplicationError> {
    if value.len() > u16::MAX as usize {
        return Err(ReplicationError::Config("string is too long".to_owned()));
    }
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

/// A directory holding the persisted subscription catalog.
#[derive(Clone, Debug)]
pub struct SubscriptionCatalog {
    dir: PathBuf,
}

impl SubscriptionCatalog {
    /// Opens (but does not create) a catalog directory.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The catalog directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the catalog file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(CATALOG_FILE)
    }

    /// Loads every subscription; a missing file is an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Corrupt`] when the CRC or layout is wrong.
    pub fn list(&self) -> Result<Vec<Subscription>, ReplicationError> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        if bytes.len() < 4 {
            return Err(ReplicationError::corrupt(
                "subscription catalog is truncated",
            ));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(
            crc_bytes
                .try_into()
                .map_err(|_| ReplicationError::corrupt("catalog checksum is truncated"))?,
        );
        let computed = crc32c(body);
        if stored != computed {
            return Err(ReplicationError::corrupt(format!(
                "subscription catalog checksum mismatch: stored {stored:#010X}, computed {computed:#010X}"
            )));
        }
        let mut cursor = Cursor::new(body);
        if cursor.take(8)? != CATALOG_MAGIC {
            return Err(ReplicationError::corrupt(
                "subscription catalog magic does not match",
            ));
        }
        let version = cursor.u32()?;
        if version != CATALOG_VERSION {
            return Err(ReplicationError::corrupt(format!(
                "unsupported subscription catalog version {version}"
            )));
        }
        let count = cursor.u32()? as usize;
        let mut subscriptions = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            subscriptions.push(Subscription::decode(&mut cursor)?);
        }
        cursor.finish()?;
        Ok(subscriptions)
    }

    /// Writes the whole catalog atomically.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors and rejects unencodable values.
    pub fn save_all(&self, subscriptions: &[Subscription]) -> Result<(), ReplicationError> {
        fs::create_dir_all(&self.dir)?;
        let mut body = Vec::new();
        body.extend_from_slice(&CATALOG_MAGIC);
        body.extend_from_slice(&CATALOG_VERSION.to_le_bytes());
        let count = u32::try_from(subscriptions.len())
            .map_err(|_| ReplicationError::Config("too many subscriptions".to_owned()))?;
        body.extend_from_slice(&count.to_le_bytes());
        for subscription in subscriptions {
            subscription.encode(&mut body)?;
        }
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let path = self.path();
        let tmp = path.with_extension("tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&body)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Inserts or replaces one subscription.
    ///
    /// # Errors
    ///
    /// Propagates catalog corruption and I/O errors.
    pub fn save(&self, subscription: &Subscription) -> Result<(), ReplicationError> {
        let mut subscriptions = self.list()?;
        subscriptions.retain(|existing| existing.name != subscription.name);
        subscriptions.push(subscription.clone());
        subscriptions.sort_by(|left, right| left.name.cmp(&right.name));
        self.save_all(&subscriptions)
    }

    /// Loads one subscription by name.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionNotFound`] when absent.
    pub fn load(&self, name: &str) -> Result<Subscription, ReplicationError> {
        self.list()?
            .into_iter()
            .find(|subscription| subscription.name == name)
            .ok_or_else(|| ReplicationError::SubscriptionNotFound(name.to_owned()))
    }

    /// `CREATE SUBSCRIPTION` stub: records a new enabled subscription.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionExists`] for a duplicate name.
    pub fn create_subscription(
        &self,
        name: &str,
        conninfo: &str,
        publications: Vec<String>,
        slot_name: &str,
    ) -> Result<Subscription, ReplicationError> {
        if self
            .list()?
            .iter()
            .any(|subscription| subscription.name == name)
        {
            return Err(ReplicationError::SubscriptionExists(name.to_owned()));
        }
        let subscription = Subscription::new(name, conninfo, publications, slot_name);
        self.save(&subscription)?;
        Ok(subscription)
    }

    /// `ALTER SUBSCRIPTION ... REFRESH PUBLICATION` stub: replaces the
    /// publication list.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionNotFound`] when absent.
    pub fn alter_subscription_refresh(
        &self,
        name: &str,
        publications: Vec<String>,
    ) -> Result<Subscription, ReplicationError> {
        let mut subscription = self.load(name)?;
        subscription.publications = publications;
        self.save(&subscription)?;
        Ok(subscription)
    }

    /// Enables or disables a subscription.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionNotFound`] when absent.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<Subscription, ReplicationError> {
        let mut subscription = self.load(name)?;
        subscription.enabled = enabled;
        self.save(&subscription)?;
        Ok(subscription)
    }

    /// Sets the origin filter.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionNotFound`] when absent.
    pub fn set_origin(
        &self,
        name: &str,
        origin: Option<String>,
    ) -> Result<Subscription, ReplicationError> {
        let mut subscription = self.load(name)?;
        subscription.origin = origin;
        self.save(&subscription)?;
        Ok(subscription)
    }

    /// Removes one subscription.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SubscriptionNotFound`] when absent.
    pub fn drop_subscription(&self, name: &str) -> Result<(), ReplicationError> {
        let mut subscriptions = self.list()?;
        let before = subscriptions.len();
        subscriptions.retain(|subscription| subscription.name != name);
        if subscriptions.len() == before {
            return Err(ReplicationError::SubscriptionNotFound(name.to_owned()));
        }
        self.save_all(&subscriptions)
    }
}

struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ReplicationError> {
        if self.data.len() < len {
            return Err(ReplicationError::corrupt(
                "subscription catalog is truncated",
            ));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ReplicationError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ReplicationError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn string(&mut self, max: usize) -> Result<String, ReplicationError> {
        let len = self.u16()? as usize;
        if len > max {
            return Err(ReplicationError::corrupt("subscription string is too long"));
        }
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ReplicationError::corrupt("subscription string is not UTF-8"))
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt(
                "trailing bytes in subscription catalog",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SubscriptionCatalog;
    use crate::error::ReplicationError;
    use crate::test_support::TempDir;

    fn catalog(dir: &TempDir) -> SubscriptionCatalog {
        SubscriptionCatalog::new(dir.path().join("pg_subscription"))
    }

    #[test]
    fn create_and_load_roundtrip() {
        let dir = TempDir::new("subscription_create");
        let catalog = catalog(&dir);
        assert!(catalog.list().unwrap().is_empty());
        let subscription = catalog
            .create_subscription(
                "sub",
                "host=127.0.0.1 port=5432 dbname=app",
                vec!["pub1".to_owned(), "pub2".to_owned()],
                "sub_slot",
            )
            .unwrap();
        assert!(subscription.enabled);
        assert_eq!(subscription.origin, None);
        assert_eq!(catalog.load("sub").unwrap(), subscription);
    }

    #[test]
    fn duplicate_subscription_is_rejected() {
        let dir = TempDir::new("subscription_duplicate");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("sub", "conn", vec!["p".to_owned()], "s")
            .unwrap();
        assert!(matches!(
            catalog.create_subscription("sub", "conn", vec![], "s"),
            Err(ReplicationError::SubscriptionExists(name)) if name == "sub"
        ));
    }

    #[test]
    fn refresh_replaces_publications() {
        let dir = TempDir::new("subscription_refresh");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("sub", "conn", vec!["old".to_owned()], "s")
            .unwrap();
        let refreshed = catalog
            .alter_subscription_refresh("sub", vec!["new".to_owned(), "other".to_owned()])
            .unwrap();
        assert_eq!(refreshed.publications, ["new", "other"]);
        assert_eq!(catalog.load("sub").unwrap().publications, ["new", "other"]);
        assert!(matches!(
            catalog.alter_subscription_refresh("missing", Vec::new()),
            Err(ReplicationError::SubscriptionNotFound(_))
        ));
    }

    #[test]
    fn enable_disable_and_origin_are_persisted() {
        let dir = TempDir::new("subscription_flags");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("sub", "conn", vec![], "s")
            .unwrap();
        assert!(!catalog.set_enabled("sub", false).unwrap().enabled);
        assert!(!catalog.load("sub").unwrap().enabled);
        catalog
            .set_origin("sub", Some("origin-a".to_owned()))
            .unwrap();
        assert_eq!(
            catalog.load("sub").unwrap().origin.as_deref(),
            Some("origin-a")
        );
        catalog.set_origin("sub", None).unwrap();
        assert_eq!(catalog.load("sub").unwrap().origin, None);
    }

    #[test]
    fn drop_removes_the_subscription() {
        let dir = TempDir::new("subscription_drop");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("a", "conn", vec![], "s")
            .unwrap();
        catalog
            .create_subscription("b", "conn", vec![], "s")
            .unwrap();
        catalog.drop_subscription("a").unwrap();
        let names: Vec<String> = catalog
            .list()
            .unwrap()
            .into_iter()
            .map(|subscription| subscription.name)
            .collect();
        assert_eq!(names, ["b"]);
        assert!(matches!(
            catalog.drop_subscription("a"),
            Err(ReplicationError::SubscriptionNotFound(_))
        ));
    }

    #[test]
    fn corrupted_catalog_is_rejected() {
        let dir = TempDir::new("subscription_corrupt");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("sub", "conn", vec!["p".to_owned()], "s")
            .unwrap();
        let path = catalog.path();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(catalog.list().unwrap_err().is_corrupt());
    }

    #[test]
    fn list_is_sorted_by_name() {
        let dir = TempDir::new("subscription_sorted");
        let catalog = catalog(&dir);
        catalog
            .create_subscription("zeta", "c", vec![], "s")
            .unwrap();
        catalog
            .create_subscription("alpha", "c", vec![], "s")
            .unwrap();
        let names: Vec<String> = catalog
            .list()
            .unwrap()
            .into_iter()
            .map(|subscription| subscription.name)
            .collect();
        assert_eq!(names, ["alpha", "zeta"]);
    }
}
