//! Replication slots.
//!
//! A physical slot pins the WAL a standby still needs: the primary may not
//! recycle segments at or after the slot's `restart_lsn`.  A logical slot
//! additionally records the output plugin and the xmin horizons needed to
//! decode changes.  Slot state lives in one small file per slot under a slot
//! directory.  Each file carries a magic number, a format version and a
//! CRC32C, so a torn or damaged file is rejected instead of being trusted.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;
use rusty_wal::{Lsn, SegmentNaming, TimelineId};

use crate::error::ReplicationError;

/// Longest accepted replication slot name, matching PostgreSQL.
pub const MAX_SLOT_NAME_LEN: usize = 63;

const SLOT_MAGIC: [u8; 8] = *b"RPSLOT01";
const SLOT_VERSION: u32 = 3;
const SLOT_VERSION_V2: u32 = 2;
const SLOT_VERSION_V1: u32 = 1;
const MAX_PLUGIN_NAME_LEN: usize = 64;
const MAX_DATABASE_NAME_LEN: usize = 63;

/// Whether a slot streams physical WAL or decoded logical changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
    /// Streams raw WAL to a standby.
    Physical,
    /// Streams decoded changes through an output plugin.
    Logical,
}

impl SlotKind {
    /// The on-disk byte for this kind.
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Physical => 0,
            Self::Logical => 1,
        }
    }

    /// Decodes an on-disk kind byte.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Physical),
            1 => Some(Self::Logical),
            _ => None,
        }
    }
}

/// State of a replication slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlot {
    /// Slot name.
    pub name: String,
    /// Whether the slot is physical or logical.
    pub kind: SlotKind,
    /// Output plugin; `None` for physical slots.
    pub plugin: Option<String>,
    /// Oldest WAL position the slot still needs.
    pub restart_lsn: Lsn,
    /// Last WAL position confirmed by the consumer.
    pub confirmed_flush_lsn: Lsn,
    /// Oldest catalog transaction id the slot needs.
    pub catalog_xmin: u32,
    /// Oldest transaction id the slot needs.
    pub xmin: u32,
    /// Database the logical slot belongs to.
    pub database: Option<String>,
    /// Whether the slot supports two-phase decoding.
    pub two_phase: bool,
    /// Process id currently streaming from the slot, if any.
    pub active_pid: Option<u32>,
}

/// Alias kept for callers that only deal with physical slots.
pub type PhysicalSlot = ReplicationSlot;

/// Positions a logical decoder wants a slot to remember.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotHorizon {
    /// Last LSN the consumer confirmed.
    pub confirmed_flush_lsn: Lsn,
    /// Oldest WAL position still needed.
    pub restart_lsn: Lsn,
    /// Oldest catalog transaction id still needed.
    pub catalog_xmin: u32,
    /// Oldest transaction id still needed.
    pub xmin: u32,
}

impl ReplicationSlot {
    /// Creates an inactive physical slot starting at `restart_lsn`.
    pub fn new(name: impl Into<String>, restart_lsn: Lsn) -> Self {
        Self {
            name: name.into(),
            kind: SlotKind::Physical,
            plugin: None,
            restart_lsn,
            confirmed_flush_lsn: restart_lsn,
            catalog_xmin: 0,
            xmin: 0,
            database: None,
            two_phase: false,
            active_pid: None,
        }
    }

    /// Creates an inactive logical slot for `plugin` at `restart_lsn`.
    pub fn logical(name: impl Into<String>, plugin: impl Into<String>, restart_lsn: Lsn) -> Self {
        Self {
            name: name.into(),
            kind: SlotKind::Logical,
            plugin: Some(plugin.into()),
            restart_lsn,
            confirmed_flush_lsn: restart_lsn,
            catalog_xmin: 0,
            xmin: 0,
            database: None,
            two_phase: false,
            active_pid: None,
        }
    }

    /// Sets the database name.
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    /// Sets the two-phase flag.
    pub fn with_two_phase(mut self, two_phase: bool) -> Self {
        self.two_phase = two_phase;
        self
    }

    /// Whether this is a physical slot.
    pub fn is_physical(&self) -> bool {
        self.kind == SlotKind::Physical
    }

    /// Whether this is a logical slot.
    pub fn is_logical(&self) -> bool {
        self.kind == SlotKind::Logical
    }

    /// Whether a process currently holds the slot.
    pub fn is_active(&self) -> bool {
        self.active_pid.is_some()
    }

    /// Serializes the slot with its CRC32C appended.
    fn encode(&self) -> Result<Vec<u8>, ReplicationError> {
        if self.name.len() > MAX_SLOT_NAME_LEN {
            return Err(ReplicationError::InvalidName(self.name.clone()));
        }
        let plugin = self.plugin.as_deref().unwrap_or("");
        if plugin.len() > MAX_PLUGIN_NAME_LEN {
            return Err(ReplicationError::Config(format!(
                "output plugin name {:?} is too long",
                plugin
            )));
        }
        let mut out = Vec::with_capacity(80 + self.name.len() + plugin.len());
        out.extend_from_slice(&SLOT_MAGIC);
        out.extend_from_slice(&SLOT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        out.extend_from_slice(self.name.as_bytes());
        out.extend_from_slice(&(plugin.len() as u16).to_le_bytes());
        out.extend_from_slice(plugin.as_bytes());
        out.extend_from_slice(&self.restart_lsn.as_u64().to_le_bytes());
        out.extend_from_slice(&self.confirmed_flush_lsn.as_u64().to_le_bytes());
        out.extend_from_slice(&self.catalog_xmin.to_le_bytes());
        out.extend_from_slice(&self.xmin.to_le_bytes());
        match &self.database {
            Some(database) => {
                if database.len() > MAX_DATABASE_NAME_LEN {
                    return Err(ReplicationError::Config(
                        "database name is too long".to_owned(),
                    ));
                }
                out.push(1);
                out.extend_from_slice(&(database.len() as u16).to_le_bytes());
                out.extend_from_slice(database.as_bytes());
            }
            None => out.push(0),
        }
        out.push(u8::from(self.two_phase));
        out.push(self.kind.as_byte());
        let active_pid = self.active_pid.map_or(-1, |pid| pid as i32);
        out.extend_from_slice(&active_pid.to_le_bytes());
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Parses a slot file, verifying its CRC and structure.
    ///
    /// Older version 1 and 2 files are still accepted; fields they lack default
    /// to `None`, `false` or zero.
    fn decode(bytes: &[u8]) -> Result<Self, ReplicationError> {
        if bytes.len() < 4 {
            return Err(ReplicationError::corrupt("slot file is truncated"));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored_crc = u32::from_le_bytes(
            crc_bytes
                .try_into()
                .map_err(|_| ReplicationError::corrupt("slot file checksum is truncated"))?,
        );
        let actual_crc = crc32c(body);
        if stored_crc != actual_crc {
            return Err(ReplicationError::corrupt(format!(
                "slot file checksum mismatch: stored {stored_crc:#010X}, computed {actual_crc:#010X}"
            )));
        }
        let mut cursor = Cursor::new(body);
        if cursor.take(8)? != SLOT_MAGIC {
            return Err(ReplicationError::corrupt("slot file magic does not match"));
        }
        let version = cursor.u32()?;
        if !matches!(version, SLOT_VERSION | SLOT_VERSION_V2 | SLOT_VERSION_V1) {
            return Err(ReplicationError::corrupt(format!(
                "unsupported slot file version {version}"
            )));
        }
        let name_len = cursor.u16()? as usize;
        if name_len == 0 || name_len > MAX_SLOT_NAME_LEN {
            return Err(ReplicationError::corrupt("invalid slot name length"));
        }
        let name = std::str::from_utf8(cursor.take(name_len)?)
            .map_err(|_| ReplicationError::corrupt("slot name is not valid UTF-8"))?
            .to_owned();
        let plugin_len = cursor.u16()? as usize;
        if plugin_len > MAX_PLUGIN_NAME_LEN {
            return Err(ReplicationError::corrupt("invalid plugin name length"));
        }
        let plugin = std::str::from_utf8(cursor.take(plugin_len)?)
            .map_err(|_| ReplicationError::corrupt("plugin name is not valid UTF-8"))?;
        let plugin = if plugin.is_empty() {
            None
        } else {
            Some(plugin.to_owned())
        };
        let restart_lsn = Lsn::new(cursor.u64()?);
        let confirmed_flush_lsn = Lsn::new(cursor.u64()?);
        let catalog_xmin = cursor.u32()?;
        let mut database = None;
        let mut two_phase = false;
        let (xmin, kind) = if version == SLOT_VERSION_V1 {
            let kind = if plugin.is_some() {
                SlotKind::Logical
            } else {
                SlotKind::Physical
            };
            (0, kind)
        } else {
            let xmin = cursor.u32()?;
            if version == SLOT_VERSION {
                if cursor.u8()? != 0 {
                    let len = cursor.u16()? as usize;
                    if len > MAX_DATABASE_NAME_LEN {
                        return Err(ReplicationError::corrupt("invalid database name length"));
                    }
                    database = Some(
                        std::str::from_utf8(cursor.take(len)?)
                            .map_err(|_| {
                                ReplicationError::corrupt("database name is not valid UTF-8")
                            })?
                            .to_owned(),
                    );
                }
                two_phase = match cursor.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(ReplicationError::corrupt("invalid two-phase flag")),
                };
            }
            let kind = SlotKind::from_byte(cursor.take(1)?[0])
                .ok_or_else(|| ReplicationError::corrupt("invalid slot kind"))?;
            (xmin, kind)
        };
        let active_pid = cursor.i32()?;
        let active_pid = match active_pid {
            -1 => None,
            pid if pid >= 0 => Some(pid as u32),
            _ => return Err(ReplicationError::corrupt("invalid active pid")),
        };
        cursor.finish()?;
        match (kind, &plugin) {
            (SlotKind::Physical, Some(_)) => {
                return Err(ReplicationError::corrupt(
                    "physical slot must not name an output plugin",
                ));
            }
            (SlotKind::Logical, None) => {
                return Err(ReplicationError::corrupt(
                    "logical slot must name an output plugin",
                ));
            }
            _ => {}
        }
        Ok(Self {
            name,
            kind,
            plugin,
            restart_lsn,
            confirmed_flush_lsn,
            catalog_xmin,
            xmin,
            database,
            two_phase,
            active_pid,
        })
    }
}

/// Validates a replication slot name.
///
/// Names must be 1 to 63 characters drawn from `[a-z0-9_]`.
pub fn is_valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SLOT_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// A directory of persisted physical replication slots.
#[derive(Clone, Debug)]
pub struct SlotStore {
    dir: PathBuf,
}

impl SlotStore {
    /// Opens (but does not create) a slot directory.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The slot directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of a slot's state file.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Creates a new inactive physical slot at `restart_lsn`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidName`] for an invalid name and
    /// [`ReplicationError::SlotExists`] when the slot is already present.
    pub fn create(
        &self,
        name: &str,
        restart_lsn: Lsn,
    ) -> Result<ReplicationSlot, ReplicationError> {
        self.validate(name)?;
        if self.path(name).exists() {
            return Err(ReplicationError::SlotExists(name.to_owned()));
        }
        let slot = ReplicationSlot::new(name, restart_lsn);
        self.save(&slot)?;
        Ok(slot)
    }

    /// Creates a new inactive logical slot for `plugin` at `restart_lsn`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidName`] for an invalid name,
    /// [`ReplicationError::SlotExists`] when the slot is already present and
    /// [`ReplicationError::Config`] for an empty plugin name.
    pub fn create_logical(
        &self,
        name: &str,
        plugin: &str,
        restart_lsn: Lsn,
    ) -> Result<ReplicationSlot, ReplicationError> {
        self.validate(name)?;
        if plugin.is_empty() {
            return Err(ReplicationError::Config(
                "logical slot needs an output plugin".to_owned(),
            ));
        }
        if self.path(name).exists() {
            return Err(ReplicationError::SlotExists(name.to_owned()));
        }
        let slot = ReplicationSlot::logical(name, plugin, restart_lsn);
        self.save(&slot)?;
        Ok(slot)
    }

    /// Loads and verifies a slot.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SlotNotFound`] when the file is missing and
    /// [`ReplicationError::Corrupt`] when it fails its checks.
    pub fn load(&self, name: &str) -> Result<ReplicationSlot, ReplicationError> {
        self.validate(name)?;
        match fs::read(self.path(name)) {
            Ok(bytes) => ReplicationSlot::decode(&bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Err(ReplicationError::SlotNotFound(name.to_owned()))
            }
            Err(err) => Err(ReplicationError::Io(err)),
        }
    }

    /// Atomically writes a slot's state.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidName`] for an invalid name and I/O
    /// errors when the directory or file cannot be written.
    pub fn save(&self, slot: &ReplicationSlot) -> Result<(), ReplicationError> {
        self.validate(&slot.name)?;
        fs::create_dir_all(&self.dir)?;
        let bytes = slot.encode()?;
        let final_path = self.path(&slot.name);
        let tmp_path = self.dir.join(format!(".{}.tmp", slot.name));
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    }

    /// Marks a slot active for `pid`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SlotActive`] when another process already
    /// holds the slot, and [`ReplicationError::Config`] when `pid` is zero.
    pub fn reserve(&self, name: &str, pid: u32) -> Result<ReplicationSlot, ReplicationError> {
        if pid == 0 {
            return Err(ReplicationError::Config(
                "active process id must be non-zero".to_owned(),
            ));
        }
        let mut slot = self.load(name)?;
        if let Some(holder) = slot.active_pid {
            return Err(ReplicationError::SlotActive {
                name: name.to_owned(),
                pid: holder,
            });
        }
        slot.active_pid = Some(pid);
        self.save(&slot)?;
        Ok(slot)
    }

    /// Releases a slot held by `pid`.
    ///
    /// Releasing an inactive slot is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SlotActive`] when a different process holds
    /// the slot.
    pub fn release(&self, name: &str, pid: u32) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        match slot.active_pid {
            Some(holder) if holder != pid => Err(ReplicationError::SlotActive {
                name: name.to_owned(),
                pid: holder,
            }),
            _ => {
                slot.active_pid = None;
                self.save(&slot)?;
                Ok(slot)
            }
        }
    }

    /// Advances `restart_lsn` (and `confirmed_flush_lsn`) from standby feedback.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidLsn`] when `lsn` is behind the
    /// current restart position; positions only move forward.
    pub fn advance_restart(
        &self,
        name: &str,
        lsn: Lsn,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        if lsn < slot.restart_lsn {
            return Err(ReplicationError::InvalidLsn(lsn));
        }
        slot.restart_lsn = lsn;
        slot.confirmed_flush_lsn = slot.confirmed_flush_lsn.max(lsn);
        self.save(&slot)?;
        Ok(slot)
    }

    /// Advances `confirmed_flush_lsn` from standby feedback.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidLsn`] when `lsn` moves backwards.
    pub fn advance_confirmed_flush(
        &self,
        name: &str,
        lsn: Lsn,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        if lsn < slot.confirmed_flush_lsn {
            return Err(ReplicationError::InvalidLsn(lsn));
        }
        slot.confirmed_flush_lsn = lsn;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Advances a slot's decoding horizon.
    ///
    /// `confirmed_flush_lsn` and `restart_lsn` never move backwards;
    /// `catalog_xmin` and `xmin` are replaced with the decoder's current view.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidLsn`] when either LSN would regress.
    pub fn maintain(
        &self,
        name: &str,
        horizon: SlotHorizon,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        if horizon.confirmed_flush_lsn < slot.confirmed_flush_lsn {
            return Err(ReplicationError::InvalidLsn(horizon.confirmed_flush_lsn));
        }
        if horizon.restart_lsn < slot.restart_lsn {
            return Err(ReplicationError::InvalidLsn(horizon.restart_lsn));
        }
        slot.confirmed_flush_lsn = horizon.confirmed_flush_lsn;
        slot.restart_lsn = horizon.restart_lsn;
        slot.catalog_xmin = horizon.catalog_xmin;
        slot.xmin = horizon.xmin;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Stores the slot's oldest catalog transaction id.
    pub fn set_catalog_xmin(
        &self,
        name: &str,
        catalog_xmin: u32,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        slot.catalog_xmin = catalog_xmin;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Stores the slot's oldest needed transaction id.
    pub fn set_xmin(&self, name: &str, xmin: u32) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        slot.xmin = xmin;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Sets the database of a logical slot.
    pub fn set_database(
        &self,
        name: &str,
        database: Option<String>,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        slot.database = database;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Sets the slot's two-phase decoding flag.
    pub fn set_two_phase(
        &self,
        name: &str,
        two_phase: bool,
    ) -> Result<ReplicationSlot, ReplicationError> {
        let mut slot = self.load(name)?;
        slot.two_phase = two_phase;
        self.save(&slot)?;
        Ok(slot)
    }

    /// Drops a slot and deletes its state file.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SlotActive`] while the slot is in use.
    pub fn drop_slot(&self, name: &str) -> Result<(), ReplicationError> {
        let slot = self.load(name)?;
        if let Some(pid) = slot.active_pid {
            return Err(ReplicationError::SlotActive {
                name: name.to_owned(),
                pid,
            });
        }
        fs::remove_file(self.path(name))?;
        Ok(())
    }

    /// Lists every slot in the directory, sorted by name.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors and corruption of any slot file.
    pub fn list(&self) -> Result<Vec<ReplicationSlot>, ReplicationError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        let mut slots = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_valid_slot_name(name) {
                continue;
            }
            slots.push(self.load(name)?);
        }
        slots.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(slots)
    }

    /// WAL segment numbers that must be kept for a slot.
    ///
    /// The range runs from the segment containing `restart_lsn` through the
    /// segment containing `end_lsn`, inclusive.
    pub fn wal_segments_to_retain(
        &self,
        name: &str,
        end_lsn: Lsn,
        segment_size: u64,
        timeline: TimelineId,
    ) -> Result<Vec<u64>, ReplicationError> {
        let slot = self.load(name)?;
        let naming = SegmentNaming::new(timeline, segment_size)?;
        let first = naming.segment_number(slot.restart_lsn);
        let last = naming.segment_number(end_lsn);
        if last < first {
            return Err(ReplicationError::InvalidLsn(end_lsn));
        }
        Ok((first..=last).collect())
    }

    /// Deletes WAL segments older than the slot's restart position.
    ///
    /// Returns the segment numbers that were retained.  Files whose names are
    /// not 24-digit hexadecimal WAL segment names, or that belong to another
    /// timeline, are left untouched.
    pub fn prune_wal(
        &self,
        name: &str,
        wal_dir: impl AsRef<Path>,
        end_lsn: Lsn,
        segment_size: u64,
        timeline: TimelineId,
    ) -> Result<Vec<u64>, ReplicationError> {
        let retained = self.wal_segments_to_retain(name, end_lsn, segment_size, timeline)?;
        let first = retained.first().copied().unwrap_or(0);
        let naming = SegmentNaming::new(timeline, segment_size)?;
        let wal_dir = wal_dir.as_ref();
        let entries = match fs::read_dir(wal_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(retained),
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let Some(segment) = parse_segment_name(file_name, &naming) else {
                continue;
            };
            if segment < first {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(retained)
    }

    fn validate(&self, name: &str) -> Result<(), ReplicationError> {
        if is_valid_slot_name(name) {
            Ok(())
        } else {
            Err(ReplicationError::InvalidName(name.to_owned()))
        }
    }
}

fn parse_segment_name(file_name: &str, naming: &SegmentNaming) -> Option<u64> {
    if file_name.len() != 24 || !file_name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let timeline = u32::from_str_radix(&file_name[..8], 16).ok()?;
    if timeline != naming.timeline().as_u32() {
        return None;
    }
    let log = u64::from_str_radix(&file_name[8..16], 16).ok()?;
    let seg = u64::from_str_radix(&file_name[16..24], 16).ok()?;
    Some(log * naming.segments_per_log() + seg)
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
            return Err(ReplicationError::corrupt("slot file is truncated"));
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
            .map_err(|_| ReplicationError::corrupt("truncated u16 in slot file"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u32 in slot file"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated i32 in slot file"))?;
        Ok(i32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u64 in slot file"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt("trailing bytes in slot file"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ReplicationSlot, SlotKind, SlotStore, is_valid_slot_name};
    use crate::error::ReplicationError;
    use crate::test_support::TempDir;
    use rusty_wal::{Lsn, SegmentNaming, TimelineId};

    fn store(dir: &TempDir) -> SlotStore {
        SlotStore::new(dir.path().join("pg_replslot"))
    }

    #[test]
    fn create_persists_and_loads() {
        let dir = TempDir::new("slot_create");
        let store = store(&dir);
        let slot = store.create("standby_1", Lsn::new(0x1000)).unwrap();
        assert_eq!(slot.name, "standby_1");
        assert_eq!(slot.plugin, None);
        assert_eq!(slot.restart_lsn, Lsn::new(0x1000));
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(0x1000));
        assert!(!slot.is_active());
        assert_eq!(store.load("standby_1").unwrap(), slot);
    }

    #[test]
    fn creating_a_duplicate_is_rejected() {
        let dir = TempDir::new("slot_dup");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        assert!(matches!(
            store.create("s", Lsn::ZERO),
            Err(ReplicationError::SlotExists(name)) if name == "s"
        ));
    }

    #[test]
    fn invalid_names_are_rejected() {
        for name in ["", "Upper", "with-dash", "with space", &"x".repeat(64)] {
            assert!(!is_valid_slot_name(name), "{name:?} should be invalid");
            let dir = TempDir::new("slot_name");
            let store = store(&dir);
            assert!(matches!(
                store.create(name, Lsn::ZERO),
                Err(ReplicationError::InvalidName(_))
            ));
        }
        assert!(is_valid_slot_name("standby_1"));
        assert!(is_valid_slot_name(&"x".repeat(63)));
    }

    #[test]
    fn checksum_corruption_is_detected() {
        let dir = TempDir::new("slot_crc");
        let store = store(&dir);
        store.create("s", Lsn::new(42)).unwrap();
        let path = store.path("s");
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let err = store.load("s").unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn truncated_slot_file_is_rejected() {
        let dir = TempDir::new("slot_truncated");
        let store = store(&dir);
        store.create("s", Lsn::new(42)).unwrap();
        let path = store.path("s");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(store.load("s").unwrap_err().is_corrupt());
    }

    #[test]
    fn missing_slot_reports_not_found() {
        let dir = TempDir::new("slot_missing");
        let store = store(&dir);
        assert!(matches!(
            store.load("nope"),
            Err(ReplicationError::SlotNotFound(name)) if name == "nope"
        ));
    }

    #[test]
    fn reserve_and_release_roundtrip() {
        let dir = TempDir::new("slot_reserve");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        let slot = store.reserve("s", 1234).unwrap();
        assert_eq!(slot.active_pid, Some(1234));
        assert!(matches!(
            store.reserve("s", 5678),
            Err(ReplicationError::SlotActive { pid: 1234, .. })
        ));
        assert!(matches!(
            store.release("s", 5678),
            Err(ReplicationError::SlotActive { pid: 1234, .. })
        ));
        let slot = store.release("s", 1234).unwrap();
        assert!(!slot.is_active());
        store.reserve("s", 5678).unwrap();
    }

    #[test]
    fn reserve_with_zero_pid_is_rejected() {
        let dir = TempDir::new("slot_pid");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        assert!(matches!(
            store.reserve("s", 0),
            Err(ReplicationError::Config(_))
        ));
    }

    #[test]
    fn restart_advance_is_monotonic() {
        let dir = TempDir::new("slot_advance");
        let store = store(&dir);
        store.create("s", Lsn::new(100)).unwrap();
        let slot = store.advance_restart("s", Lsn::new(200)).unwrap();
        assert_eq!(slot.restart_lsn, Lsn::new(200));
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(200));
        assert!(matches!(
            store.advance_restart("s", Lsn::new(150)),
            Err(ReplicationError::InvalidLsn(lsn)) if lsn == Lsn::new(150)
        ));
        assert_eq!(store.load("s").unwrap().restart_lsn, Lsn::new(200));
    }

    #[test]
    fn confirmed_flush_advances_independently() {
        let dir = TempDir::new("slot_flush");
        let store = store(&dir);
        store.create("s", Lsn::new(100)).unwrap();
        let slot = store.advance_confirmed_flush("s", Lsn::new(300)).unwrap();
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(300));
        assert_eq!(slot.restart_lsn, Lsn::new(100));
        assert!(matches!(
            store.advance_confirmed_flush("s", Lsn::new(250)),
            Err(ReplicationError::InvalidLsn(_))
        ));
    }

    #[test]
    fn catalog_xmin_stub_is_stored() {
        let dir = TempDir::new("slot_xmin");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        let slot = store.set_catalog_xmin("s", 42).unwrap();
        assert_eq!(slot.catalog_xmin, 42);
        assert_eq!(store.load("s").unwrap().catalog_xmin, 42);
    }

    #[test]
    fn drop_removes_the_slot() {
        let dir = TempDir::new("slot_drop");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        store.drop_slot("s").unwrap();
        assert!(matches!(
            store.load("s"),
            Err(ReplicationError::SlotNotFound(_))
        ));
        assert!(matches!(
            store.drop_slot("s"),
            Err(ReplicationError::SlotNotFound(_))
        ));
    }

    #[test]
    fn drop_rejects_an_active_slot() {
        let dir = TempDir::new("slot_drop_active");
        let store = store(&dir);
        store.create("s", Lsn::ZERO).unwrap();
        store.reserve("s", 99).unwrap();
        assert!(matches!(
            store.drop_slot("s"),
            Err(ReplicationError::SlotActive { pid: 99, .. })
        ));
        store.release("s", 99).unwrap();
        store.drop_slot("s").unwrap();
    }

    #[test]
    fn list_returns_sorted_slots_and_ignores_temporary_files() {
        let dir = TempDir::new("slot_list");
        let store = store(&dir);
        store.create("zeta", Lsn::ZERO).unwrap();
        store.create("alpha", Lsn::ZERO).unwrap();
        std::fs::write(store.dir().join(".alpha.tmp"), b"junk").unwrap();
        std::fs::write(store.dir().join("not a slot"), b"junk").unwrap();
        let names: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|slot| slot.name)
            .collect();
        assert_eq!(names, ["alpha", "zeta"]);
    }

    #[test]
    fn empty_or_missing_slot_directory_lists_nothing() {
        let dir = TempDir::new("slot_empty");
        let store = store(&dir);
        assert!(store.list().unwrap().is_empty());
        std::fs::create_dir_all(store.dir()).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn wal_segments_to_retain_covers_the_range() {
        let dir = TempDir::new("slot_retain");
        let store = store(&dir);
        store.create("s", Lsn::new(64 * 2 + 5)).unwrap();
        let retained = store
            .wal_segments_to_retain("s", Lsn::new(64 * 4 + 1), 64, TimelineId::FIRST)
            .unwrap();
        assert_eq!(retained, [2, 3, 4]);
    }

    #[test]
    fn prune_wal_removes_only_unneeded_segments() {
        let dir = TempDir::new("slot_prune");
        let store = store(&dir);
        let wal_dir = dir.path().join("pg_wal");
        std::fs::create_dir_all(&wal_dir).unwrap();
        let naming = SegmentNaming::new(TimelineId::FIRST, 64).unwrap();
        for segment in 0..5 {
            std::fs::write(naming.path(&wal_dir, segment), b"wal").unwrap();
        }
        std::fs::write(wal_dir.join("000000010000000000000000.ready"), b"archived").unwrap();
        std::fs::write(wal_dir.join("000000020000000000000099"), b"other timeline").unwrap();
        std::fs::write(wal_dir.join("unrelated"), b"junk").unwrap();

        store.create("s", Lsn::new(64 * 3)).unwrap();
        let retained = store
            .prune_wal("s", &wal_dir, Lsn::new(64 * 4), 64, TimelineId::FIRST)
            .unwrap();
        assert_eq!(retained, [3, 4]);
        assert!(!naming.path(&wal_dir, 0).exists());
        assert!(!naming.path(&wal_dir, 1).exists());
        assert!(!naming.path(&wal_dir, 2).exists());
        assert!(naming.path(&wal_dir, 3).exists());
        assert!(naming.path(&wal_dir, 4).exists());
        assert!(wal_dir.join("000000010000000000000000.ready").exists());
        assert!(wal_dir.join("000000020000000000000099").exists());
        assert!(wal_dir.join("unrelated").exists());
    }

    #[test]
    fn maintain_updates_horizon_and_rejects_regression() {
        let dir = TempDir::new("slot_maintain");
        let store = store(&dir);
        store.create_logical("s", "pgoutput", Lsn::new(10)).unwrap();
        let slot = store
            .maintain(
                "s",
                super::SlotHorizon {
                    confirmed_flush_lsn: Lsn::new(30),
                    restart_lsn: Lsn::new(20),
                    catalog_xmin: 4,
                    xmin: 3,
                },
            )
            .unwrap();
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(30));
        assert_eq!(slot.restart_lsn, Lsn::new(20));
        assert_eq!(slot.catalog_xmin, 4);
        assert_eq!(slot.xmin, 3);

        assert!(matches!(
            store.maintain(
                "s",
                super::SlotHorizon {
                    confirmed_flush_lsn: Lsn::new(5),
                    restart_lsn: Lsn::new(20),
                    catalog_xmin: 0,
                    xmin: 0,
                },
            ),
            Err(ReplicationError::InvalidLsn(_))
        ));
        assert!(matches!(
            store.maintain(
                "s",
                super::SlotHorizon {
                    confirmed_flush_lsn: Lsn::new(30),
                    restart_lsn: Lsn::new(1),
                    catalog_xmin: 0,
                    xmin: 0,
                },
            ),
            Err(ReplicationError::InvalidLsn(_))
        ));
    }

    #[test]
    fn slot_encoding_roundtrips_active_state() {
        let slot = ReplicationSlot {
            name: "s".to_owned(),
            kind: SlotKind::Logical,
            plugin: Some("pgoutput".to_owned()),
            restart_lsn: Lsn::new(7),
            confirmed_flush_lsn: Lsn::new(9),
            catalog_xmin: 3,
            xmin: 5,
            database: Some("app".to_owned()),
            two_phase: true,
            active_pid: Some(77),
        };
        let encoded = slot.encode().unwrap();
        assert_eq!(ReplicationSlot::decode(&encoded).unwrap(), slot);
    }

    #[test]
    fn logical_slot_persists_decoding_fields() {
        let dir = TempDir::new("slot_logical");
        let store = store(&dir);
        let slot = store
            .create_logical("subscriber", "pgoutput", Lsn::new(100))
            .unwrap();
        assert!(slot.is_logical());
        assert_eq!(slot.plugin.as_deref(), Some("pgoutput"));
        assert_eq!(slot.restart_lsn, Lsn::new(100));
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(100));

        store
            .advance_confirmed_flush("subscriber", Lsn::new(150))
            .unwrap();
        store.set_catalog_xmin("subscriber", 10).unwrap();
        store.set_xmin("subscriber", 20).unwrap();
        let slot = store.load("subscriber").unwrap();
        assert_eq!(slot.kind, SlotKind::Logical);
        assert_eq!(slot.plugin.as_deref(), Some("pgoutput"));
        assert_eq!(slot.restart_lsn, Lsn::new(100));
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(150));
        assert_eq!(slot.catalog_xmin, 10);
        assert_eq!(slot.xmin, 20);
    }

    #[test]
    fn logical_slot_requires_a_plugin() {
        let dir = TempDir::new("slot_logical_plugin");
        let store = store(&dir);
        assert!(matches!(
            store.create_logical("s", "", Lsn::ZERO),
            Err(ReplicationError::Config(_))
        ));
    }

    #[test]
    fn version_one_slot_files_still_load() {
        use rusty_storage::crc32c;

        let dir = TempDir::new("slot_v1");
        let store = store(&dir);
        std::fs::create_dir_all(store.dir()).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(b"RPSLOT01");
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes());
        body.push(b's');
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&11u64.to_le_bytes());
        body.extend_from_slice(&22u64.to_le_bytes());
        body.extend_from_slice(&3u32.to_le_bytes());
        body.extend_from_slice(&(-1i32).to_le_bytes());
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        std::fs::write(store.path("s"), body).unwrap();

        let slot = store.load("s").unwrap();
        assert_eq!(slot.name, "s");
        assert_eq!(slot.kind, SlotKind::Physical);
        assert_eq!(slot.plugin, None);
        assert_eq!(slot.restart_lsn, Lsn::new(11));
        assert_eq!(slot.confirmed_flush_lsn, Lsn::new(22));
        assert_eq!(slot.catalog_xmin, 3);
        assert_eq!(slot.xmin, 0);
        assert_eq!(slot.active_pid, None);
    }
}
