//! Publications: which tables, operations and columns a logical stream sends.
//!
//! A [`Publication`] lists tables with per-table operation flags and an
//! optional column list.  [`PublicationCatalog`] persists every publication in
//! one small CRC-checked file inside a directory, so the subscription side can
//! reload them after a restart.  Filtering happens while decoding: a change is
//! only emitted when the publication allows its table and operation, and its
//! tuple is projected onto the published columns.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::ReplicationError;

/// A kind of change a publication can filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeOp {
    /// A new row.
    Insert,
    /// A changed row.
    Update,
    /// A removed row.
    Delete,
    /// One or more truncated relations.
    Truncate,
}

const CATALOG_MAGIC: [u8; 8] = *b"RPPUB001";
const CATALOG_VERSION: u32 = 1;
const CATALOG_FILE: &str = "publications";
const MAX_PUBLICATION_NAME_LEN: usize = 63;
const MAX_COLUMNS: usize = 1600;

const FLAG_INSERT: u8 = 1;
const FLAG_UPDATE: u8 = 2;
const FLAG_DELETE: u8 = 4;
const FLAG_TRUNCATE: u8 = 8;

/// One table in a publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicationTable {
    /// Relation OID.
    pub relation_id: u32,
    /// Published columns, or `None` for every column.
    pub columns: Option<Vec<String>>,
    /// Whether inserts are published.
    pub insert: bool,
    /// Whether updates are published.
    pub update: bool,
    /// Whether deletes are published.
    pub delete: bool,
    /// Whether truncates are published.
    pub truncate: bool,
}

impl PublicationTable {
    /// Publishes every operation and column of `relation_id`.
    pub fn all(relation_id: u32) -> Self {
        Self {
            relation_id,
            columns: None,
            insert: true,
            update: true,
            delete: true,
            truncate: true,
        }
    }

    /// Restricts the published columns.
    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = Some(columns);
        self
    }

    /// Restricts the published operations.
    pub fn with_ops(mut self, insert: bool, update: bool, delete: bool, truncate: bool) -> Self {
        self.insert = insert;
        self.update = update;
        self.delete = delete;
        self.truncate = truncate;
        self
    }

    /// Whether `op` is published for this table.
    pub fn allows(&self, op: ChangeOp) -> bool {
        match op {
            ChangeOp::Insert => self.insert,
            ChangeOp::Update => self.update,
            ChangeOp::Delete => self.delete,
            ChangeOp::Truncate => self.truncate,
        }
    }

    fn flags(&self) -> u8 {
        let mut flags = 0;
        if self.insert {
            flags |= FLAG_INSERT;
        }
        if self.update {
            flags |= FLAG_UPDATE;
        }
        if self.delete {
            flags |= FLAG_DELETE;
        }
        if self.truncate {
            flags |= FLAG_TRUNCATE;
        }
        flags
    }
}

/// A named set of published tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    /// Publication name.
    pub name: String,
    /// Published tables.
    pub tables: Vec<PublicationTable>,
    /// Global insert flag, combined with each table's flag.
    pub publish_insert: bool,
    /// Global update flag.
    pub publish_update: bool,
    /// Global delete flag.
    pub publish_delete: bool,
    /// Global truncate flag.
    pub publish_truncate: bool,
}

impl Publication {
    /// Creates a publication that publishes every operation.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tables: Vec::new(),
            publish_insert: true,
            publish_update: true,
            publish_delete: true,
            publish_truncate: true,
        }
    }

    /// Adds a table and returns the publication.
    pub fn with_table(mut self, table: PublicationTable) -> Self {
        self.tables.push(table);
        self
    }

    /// Adds a table, replacing any earlier entry for the same relation.
    pub fn add_table(&mut self, table: PublicationTable) {
        self.tables
            .retain(|existing| existing.relation_id != table.relation_id);
        self.tables.push(table);
    }

    /// Removes a table, returning whether it was present.
    pub fn remove_table(&mut self, relation_id: u32) -> bool {
        let before = self.tables.len();
        self.tables.retain(|table| table.relation_id != relation_id);
        self.tables.len() != before
    }

    /// Looks up a published table.
    pub fn table(&self, relation_id: u32) -> Option<&PublicationTable> {
        self.tables
            .iter()
            .find(|table| table.relation_id == relation_id)
    }

    fn global_allows(&self, op: ChangeOp) -> bool {
        match op {
            ChangeOp::Insert => self.publish_insert,
            ChangeOp::Update => self.publish_update,
            ChangeOp::Delete => self.publish_delete,
            ChangeOp::Truncate => self.publish_truncate,
        }
    }

    /// Whether `op` on `relation_id` is published.
    pub fn allows(&self, relation_id: u32, op: ChangeOp) -> bool {
        self.global_allows(op)
            && self
                .table(relation_id)
                .is_some_and(|table| table.allows(op))
    }

    /// The published columns for `op`, or `None` when every column is sent or
    /// the operation is not published.  Check [`Publication::allows`] first to
    /// tell the two cases apart.
    pub fn column_filter(&self, relation_id: u32, op: ChangeOp) -> Option<&[String]> {
        if !self.allows(relation_id, op) {
            return None;
        }
        self.table(relation_id)
            .and_then(|table| table.columns.as_deref())
    }

    /// Projects `columns` onto the published column list, preserving the
    /// original order.  Returns `None` when no column is published.
    pub fn project<'a>(
        &self,
        relation_id: u32,
        op: ChangeOp,
        columns: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<String>> {
        if !self.allows(relation_id, op) {
            return None;
        }
        let filter = self.column_filter(relation_id, op);
        let columns: Vec<String> = columns.into_iter().map(str::to_owned).collect();
        let projected: Vec<String> = match filter {
            Some(allowed) => columns
                .into_iter()
                .filter(|column| allowed.iter().any(|name| name == column))
                .collect(),
            None => columns,
        };
        if projected.is_empty() {
            None
        } else {
            Some(projected)
        }
    }

    fn encode(&self, out: &mut Vec<u8>) -> Result<(), ReplicationError> {
        if self.name.is_empty() || self.name.len() > MAX_PUBLICATION_NAME_LEN {
            return Err(ReplicationError::InvalidName(self.name.clone()));
        }
        out.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        out.extend_from_slice(self.name.as_bytes());
        let mut flags = 0;
        if self.publish_insert {
            flags |= FLAG_INSERT;
        }
        if self.publish_update {
            flags |= FLAG_UPDATE;
        }
        if self.publish_delete {
            flags |= FLAG_DELETE;
        }
        if self.publish_truncate {
            flags |= FLAG_TRUNCATE;
        }
        out.push(flags);
        let count = u32::try_from(self.tables.len())
            .map_err(|_| ReplicationError::Config("too many publication tables".to_owned()))?;
        out.extend_from_slice(&count.to_le_bytes());
        for table in &self.tables {
            out.extend_from_slice(&table.relation_id.to_le_bytes());
            out.push(table.flags());
            match &table.columns {
                None => out.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(columns) => {
                    if columns.len() > MAX_COLUMNS {
                        return Err(ReplicationError::Config(
                            "too many published columns".to_owned(),
                        ));
                    }
                    let count = i32::try_from(columns.len()).map_err(|_| {
                        ReplicationError::Config("too many published columns".to_owned())
                    })?;
                    out.extend_from_slice(&count.to_be_bytes());
                    for column in columns {
                        if column.len() > u16::MAX as usize {
                            return Err(ReplicationError::Config(
                                "published column name is too long".to_owned(),
                            ));
                        }
                        out.extend_from_slice(&(column.len() as u16).to_le_bytes());
                        out.extend_from_slice(column.as_bytes());
                    }
                }
            }
        }
        Ok(())
    }

    fn decode(cursor: &mut Cursor<'_>) -> Result<Self, ReplicationError> {
        let name_len = cursor.u16()? as usize;
        if name_len == 0 || name_len > MAX_PUBLICATION_NAME_LEN {
            return Err(ReplicationError::corrupt("invalid publication name length"));
        }
        let name = std::str::from_utf8(cursor.take(name_len)?)
            .map_err(|_| ReplicationError::corrupt("publication name is not UTF-8"))?
            .to_owned();
        let flags = cursor.u8()?;
        let count = cursor.u32()? as usize;
        let mut tables = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            let relation_id = cursor.u32()?;
            let table_flags = cursor.u8()?;
            let column_count = cursor.i32()?;
            let columns = if column_count < 0 {
                None
            } else {
                let column_count = column_count as usize;
                if column_count > MAX_COLUMNS {
                    return Err(ReplicationError::corrupt("too many published columns"));
                }
                let mut columns = Vec::with_capacity(column_count);
                for _ in 0..column_count {
                    let len = cursor.u16()? as usize;
                    let column = std::str::from_utf8(cursor.take(len)?)
                        .map_err(|_| ReplicationError::corrupt("column name is not UTF-8"))?;
                    columns.push(column.to_owned());
                }
                Some(columns)
            };
            tables.push(PublicationTable {
                relation_id,
                columns,
                insert: table_flags & FLAG_INSERT != 0,
                update: table_flags & FLAG_UPDATE != 0,
                delete: table_flags & FLAG_DELETE != 0,
                truncate: table_flags & FLAG_TRUNCATE != 0,
            });
        }
        Ok(Self {
            name,
            tables,
            publish_insert: flags & FLAG_INSERT != 0,
            publish_update: flags & FLAG_UPDATE != 0,
            publish_delete: flags & FLAG_DELETE != 0,
            publish_truncate: flags & FLAG_TRUNCATE != 0,
        })
    }
}

/// Whether any publication allows `op` on `relation_id`.
pub fn any_allows(publications: &[Publication], relation_id: u32, op: ChangeOp) -> bool {
    publications
        .iter()
        .any(|publication| publication.allows(relation_id, op))
}

/// Union of the published columns across publications.
///
/// Returns `None` when at least one allowing publication sends every column
/// (or when no publication allows the operation).
pub fn published_columns(
    publications: &[Publication],
    relation_id: u32,
    op: ChangeOp,
) -> Option<Vec<String>> {
    let mut union: Option<Vec<String>> = None;
    let mut allowed = false;
    for publication in publications {
        if !publication.allows(relation_id, op) {
            continue;
        }
        allowed = true;
        let columns = publication.column_filter(relation_id, op)?;
        let union = union.get_or_insert_with(Vec::new);
        for column in columns {
            if !union.contains(column) {
                union.push(column.clone());
            }
        }
    }
    if allowed { union } else { None }
}

/// A directory holding the persisted publication catalog.
#[derive(Clone, Debug)]
pub struct PublicationCatalog {
    dir: PathBuf,
}

impl PublicationCatalog {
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

    /// Loads every publication; a missing file is an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Corrupt`] when the CRC or layout is wrong.
    pub fn list(&self) -> Result<Vec<Publication>, ReplicationError> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        if bytes.len() < 4 {
            return Err(ReplicationError::corrupt(
                "publication catalog is truncated",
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
                "publication catalog checksum mismatch: stored {stored:#010X}, computed {computed:#010X}"
            )));
        }
        let mut cursor = Cursor::new(body);
        if cursor.take(8)? != CATALOG_MAGIC {
            return Err(ReplicationError::corrupt(
                "publication catalog magic does not match",
            ));
        }
        let version = cursor.u32()?;
        if version != CATALOG_VERSION {
            return Err(ReplicationError::corrupt(format!(
                "unsupported publication catalog version {version}"
            )));
        }
        let count = cursor.u32()? as usize;
        let mut publications = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            publications.push(Publication::decode(&mut cursor)?);
        }
        cursor.finish()?;
        Ok(publications)
    }

    /// Writes the whole catalog atomically.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors and rejects unencodable names.
    pub fn save_all(&self, publications: &[Publication]) -> Result<(), ReplicationError> {
        fs::create_dir_all(&self.dir)?;
        let mut body = Vec::new();
        body.extend_from_slice(&CATALOG_MAGIC);
        body.extend_from_slice(&CATALOG_VERSION.to_le_bytes());
        let count = u32::try_from(publications.len())
            .map_err(|_| ReplicationError::Config("too many publications".to_owned()))?;
        body.extend_from_slice(&count.to_le_bytes());
        for publication in publications {
            publication.encode(&mut body)?;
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

    /// Inserts or replaces one publication.
    ///
    /// # Errors
    ///
    /// Propagates catalog corruption and I/O errors.
    pub fn save(&self, publication: &Publication) -> Result<(), ReplicationError> {
        let mut publications = self.list()?;
        publications.retain(|existing| existing.name != publication.name);
        publications.push(publication.clone());
        publications.sort_by(|left, right| left.name.cmp(&right.name));
        self.save_all(&publications)
    }

    /// Loads one publication by name.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::PublicationNotFound`] when absent.
    pub fn load(&self, name: &str) -> Result<Publication, ReplicationError> {
        self.list()?
            .into_iter()
            .find(|publication| publication.name == name)
            .ok_or_else(|| ReplicationError::PublicationNotFound(name.to_owned()))
    }

    /// Removes one publication.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::PublicationNotFound`] when absent.
    pub fn drop_publication(&self, name: &str) -> Result<(), ReplicationError> {
        let mut publications = self.list()?;
        let before = publications.len();
        publications.retain(|publication| publication.name != name);
        if publications.len() == before {
            return Err(ReplicationError::PublicationNotFound(name.to_owned()));
        }
        self.save_all(&publications)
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
                "publication catalog is truncated",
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

    fn i32(&mut self) -> Result<i32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated i32"))?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt(
                "trailing bytes in publication catalog",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChangeOp, Publication, PublicationCatalog, PublicationTable};
    use crate::error::ReplicationError;
    use crate::test_support::TempDir;

    fn catalog(dir: &TempDir) -> PublicationCatalog {
        PublicationCatalog::new(dir.path().join("pg_publication"))
    }

    fn sample(name: &str) -> Publication {
        Publication::new(name)
            .with_table(PublicationTable::all(16_384))
            .with_table(
                PublicationTable::all(16_385)
                    .with_columns(vec!["id".to_owned(), "name".to_owned()]),
            )
    }

    #[test]
    fn catalog_roundtrips_publications() {
        let dir = TempDir::new("publication_roundtrip");
        let catalog = catalog(&dir);
        assert!(catalog.list().unwrap().is_empty());
        let beta = sample("beta");
        let alpha = sample("alpha");
        catalog.save(&beta).unwrap();
        catalog.save(&alpha).unwrap();
        let listed = catalog.list().unwrap();
        assert_eq!(listed, [alpha.clone(), beta.clone()]);
        assert_eq!(catalog.load("beta").unwrap(), beta);
    }

    #[test]
    fn saving_replaces_the_same_name() {
        let dir = TempDir::new("publication_replace");
        let catalog = catalog(&dir);
        catalog.save(&sample("p")).unwrap();
        let mut changed = sample("p");
        changed.tables.clear();
        catalog.save(&changed).unwrap();
        let listed = catalog.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], changed);
    }

    #[test]
    fn missing_publication_reports_not_found() {
        let dir = TempDir::new("publication_missing");
        let catalog = catalog(&dir);
        assert!(matches!(
            catalog.load("nope"),
            Err(ReplicationError::PublicationNotFound(name)) if name == "nope"
        ));
        assert!(matches!(
            catalog.drop_publication("nope"),
            Err(ReplicationError::PublicationNotFound(_))
        ));
    }

    #[test]
    fn drop_removes_one_publication() {
        let dir = TempDir::new("publication_drop");
        let catalog = catalog(&dir);
        catalog.save(&sample("a")).unwrap();
        catalog.save(&sample("b")).unwrap();
        catalog.drop_publication("a").unwrap();
        let names: Vec<String> = catalog
            .list()
            .unwrap()
            .into_iter()
            .map(|publication| publication.name)
            .collect();
        assert_eq!(names, ["b"]);
    }

    #[test]
    fn corrupted_catalog_is_rejected() {
        let dir = TempDir::new("publication_corrupt");
        let catalog = catalog(&dir);
        catalog.save(&sample("p")).unwrap();
        let path = catalog.path();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(catalog.list().unwrap_err().is_corrupt());
    }

    #[test]
    fn filtering_honours_table_and_operation_flags() {
        let publication = Publication::new("p")
            .with_table(PublicationTable::all(1).with_ops(true, false, true, false));
        assert!(publication.allows(1, ChangeOp::Insert));
        assert!(!publication.allows(1, ChangeOp::Update));
        assert!(publication.allows(1, ChangeOp::Delete));
        assert!(!publication.allows(1, ChangeOp::Truncate));
        assert!(!publication.allows(2, ChangeOp::Insert));
    }

    #[test]
    fn global_flags_disable_operations_for_every_table() {
        let mut publication = Publication::new("p").with_table(PublicationTable::all(1));
        publication.publish_update = false;
        assert!(publication.allows(1, ChangeOp::Insert));
        assert!(!publication.allows(1, ChangeOp::Update));
    }

    #[test]
    fn column_lists_project_tuples() {
        let publication = Publication::new("p").with_table(
            PublicationTable::all(1).with_columns(vec!["id".to_owned(), "name".to_owned()]),
        );
        assert_eq!(
            publication.project(1, ChangeOp::Insert, ["name", "ignored", "id"]),
            Some(vec!["name".to_owned(), "id".to_owned()])
        );
        assert_eq!(publication.project(1, ChangeOp::Insert, ["ignored"]), None);
        assert_eq!(publication.project(2, ChangeOp::Insert, ["id"]), None);
        assert_eq!(
            publication.column_filter(1, ChangeOp::Insert),
            Some(["id".to_owned(), "name".to_owned()].as_slice())
        );
    }

    #[test]
    fn adding_a_table_replaces_the_old_entry() {
        let mut publication = Publication::new("p").with_table(PublicationTable::all(1));
        publication.add_table(PublicationTable::all(1).with_columns(vec!["id".to_owned()]));
        assert_eq!(publication.tables.len(), 1);
        assert!(publication.table(1).unwrap().columns.is_some());
        assert!(publication.remove_table(1));
        assert!(!publication.remove_table(1));
        assert!(publication.table(1).is_none());
    }
}
