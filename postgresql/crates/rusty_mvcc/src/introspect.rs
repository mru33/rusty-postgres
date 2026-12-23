//! Introspection views for predicate locks, SSI statistics and multixacts.
//!
//! The functions here turn runtime structures into row values shaped like
//! PostgreSQL's `pg_locks`, `pg_stat_ssi` and `pg_multixact` views, and render
//! them as psql-aligned text tables.

use crate::multixact::{MultiXactId, MultiXactStatus, MultiXactStore};
use crate::ssi::{PageOrTuple, PredicateLocks, SireadLock};
use crate::xid::TransactionId;

/// One row of the `pg_locks` view for a predicate lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgLockRow {
    /// Lock type, always `siread` for predicate locks.
    pub locktype: &'static str,
    /// Database id; this crate has no database context, so it is `0`.
    pub database: u32,
    /// Relation id.
    pub relation: u32,
    /// Heap page, for page and tuple locks.
    pub page: Option<u32>,
    /// Tuple offset, for tuple locks.
    pub tuple: Option<u16>,
    /// Virtual transaction id; predicate locks do not have one.
    pub virtualxid: Option<String>,
    /// Lock mode shown in `pg_locks`.
    pub mode: &'static str,
    /// Whether the lock was granted.
    pub granted: bool,
    /// Backend process id; this crate has no backend context, so it is `0`.
    pub pid: u32,
    /// Holding transaction id.
    pub xid: TransactionId,
}

impl From<SireadLock> for PgLockRow {
    fn from(lock: SireadLock) -> Self {
        let (page, tuple) = match lock.page_or_tuple {
            PageOrTuple::Relation => (None, None),
            PageOrTuple::Page(page) => (Some(page), None),
            PageOrTuple::Tuple { page, offset } => (Some(page), Some(offset)),
        };
        Self {
            locktype: "siread",
            database: 0,
            relation: lock.relation,
            page,
            tuple,
            virtualxid: None,
            mode: "SIReadLock",
            granted: true,
            pid: 0,
            xid: lock.xid,
        }
    }
}

/// Builds `pg_locks` rows from the predicate-lock table.
#[must_use]
pub fn render_pg_locks_rows(locks: &PredicateLocks) -> Vec<PgLockRow> {
    locks
        .siread_locks()
        .into_iter()
        .map(PgLockRow::from)
        .collect()
}

/// One metric row of the `pg_stat_ssi` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgStatSsiRow {
    /// Transaction the metric belongs to, or `None` for a global metric.
    pub xid: Option<TransactionId>,
    /// Metric name.
    pub metric: &'static str,
    /// Metric value.
    pub value: u64,
}

impl PgStatSsiRow {
    /// Creates a metric row.
    #[must_use]
    pub fn new(xid: Option<TransactionId>, metric: &'static str, value: u64) -> Self {
        Self { xid, metric, value }
    }
}

/// Builds `pg_stat_ssi` rows from the predicate-lock table.
///
/// Global rows report lock counts by granularity, promotions, rw conflicts,
/// dangerous structures and serialization failures. Each transaction that
/// appears in the conflict graph also gets `in_conflicts` and `out_conflicts`
/// rows.
#[must_use]
pub fn render_pg_stat_ssi_rows(locks: &PredicateLocks) -> Vec<PgStatSsiRow> {
    let stats = locks.stats();
    let count = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
    let mut rows = vec![
        PgStatSsiRow::new(None, "locks", count(stats.locks)),
        PgStatSsiRow::new(None, "relation_locks", count(stats.relation_locks)),
        PgStatSsiRow::new(None, "page_locks", count(stats.page_locks)),
        PgStatSsiRow::new(None, "tuple_locks", count(stats.tuple_locks)),
        PgStatSsiRow::new(None, "promotions", stats.promotions),
        PgStatSsiRow::new(None, "conflicts", count(stats.rw_conflicts)),
        PgStatSsiRow::new(
            None,
            "dangerous_structures",
            count(stats.dangerous_structures),
        ),
        PgStatSsiRow::new(None, "serialization_failures", stats.serialization_failures),
    ];
    for xid in locks.graph().xids() {
        let incoming = locks.graph().in_conflicts(xid).map_or(0, |set| set.len());
        let outgoing = locks.graph().out_conflicts(xid).map_or(0, |set| set.len());
        rows.push(PgStatSsiRow::new(
            Some(xid),
            "in_conflicts",
            count(incoming),
        ));
        rows.push(PgStatSsiRow::new(
            Some(xid),
            "out_conflicts",
            count(outgoing),
        ));
    }
    rows
}

/// One multixact row for the `pg_multixact` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiXactRow {
    /// Multixact id.
    pub mxid: MultiXactId,
    /// Members as `(xid, status)` pairs; empty when the id is not tracked.
    pub members: Vec<(TransactionId, MultiXactStatus)>,
    /// Member-slot offset, or `None` when the id is not tracked.
    pub offset: Option<u32>,
}

/// Builds `pg_multixact` rows for `ids`.
///
/// Missing ids produce a row with no members and no offset so the caller can
/// see that they are gone.
#[must_use]
pub fn render_multixact_rows(store: &MultiXactStore, ids: &[MultiXactId]) -> Vec<MultiXactRow> {
    ids.iter()
        .map(|&mxid| MultiXactRow {
            mxid,
            members: store
                .members(mxid)
                .unwrap_or_default()
                .into_iter()
                .map(|member| (member.xid, member.status))
                .collect(),
            offset: store.offset(mxid),
        })
        .collect()
}

/// Renders rows as a psql-aligned text table.
///
/// Columns are left-aligned and separated by ` | `; the footer reports the row
/// count.
#[must_use]
pub fn render_psql_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|header| header.len()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate().take(widths.len()) {
            widths[index] = widths[index].max(cell.len());
        }
    }

    let mut out = String::new();
    let header_cells: Vec<String> = headers.iter().map(|header| (*header).to_string()).collect();
    push_cells(&mut out, &header_cells, &widths);
    out.push('\n');
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.push_str("-+-");
        }
        out.push_str(&"-".repeat(*width));
    }
    out.push('\n');
    for row in rows {
        push_cells(&mut out, row, &widths);
        out.push('\n');
    }
    out.push_str(&format!(
        "({} row{})\n",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" }
    ));
    out
}

fn push_cells(out: &mut String, cells: &[String], widths: &[usize]) {
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.push_str(" | ");
        }
        let cell = cells.get(index).map_or("", String::as_str);
        out.push_str(cell);
        if index + 1 < widths.len() {
            for _ in cell.len()..*width {
                out.push(' ');
            }
        }
    }
}

/// Renders `pg_locks` rows as a psql table.
#[must_use]
pub fn render_pg_locks_table(rows: &[PgLockRow]) -> String {
    let headers = [
        "locktype",
        "database",
        "relation",
        "page",
        "tuple",
        "virtualxid",
        "mode",
        "granted",
        "pid",
        "xid",
    ];
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.locktype.to_string(),
                row.database.to_string(),
                row.relation.to_string(),
                row.page.map_or_else(String::new, |value| value.to_string()),
                row.tuple
                    .map_or_else(String::new, |value| value.to_string()),
                row.virtualxid.clone().unwrap_or_default(),
                row.mode.to_string(),
                if row.granted { "t" } else { "f" }.to_string(),
                row.pid.to_string(),
                row.xid.to_string(),
            ]
        })
        .collect();
    render_psql_table(&headers, &rows)
}

/// Renders `pg_stat_ssi` rows as a psql table.
#[must_use]
pub fn render_pg_stat_ssi_table(rows: &[PgStatSsiRow]) -> String {
    let headers = ["xid", "metric", "value"];
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                row.xid.map_or_else(String::new, |xid| xid.to_string()),
                row.metric.to_string(),
                row.value.to_string(),
            ]
        })
        .collect();
    render_psql_table(&headers, &rows)
}

/// Renders `pg_multixact` rows as a psql table.
#[must_use]
pub fn render_multixact_table(rows: &[MultiXactRow]) -> String {
    let headers = ["mxid", "offset", "members"];
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let members = row
                .members
                .iter()
                .map(|(xid, status)| format!("{xid} {status}"))
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                row.mxid.to_string(),
                row.offset
                    .map_or_else(String::new, |offset| offset.to_string()),
                members,
            ]
        })
        .collect();
    render_psql_table(&headers, &rows)
}

/// SQL text defining a `pg_locks` view over the row provider.
#[must_use]
pub fn pg_locks_view_sql() -> &'static str {
    "CREATE VIEW pg_locks AS\n  SELECT locktype, database, relation, page, tuple, virtualxid, mode, granted, pid, xid\n  FROM pg_lock_rows;"
}

/// SQL text defining a `pg_stat_ssi` view over the row provider.
#[must_use]
pub fn pg_stat_ssi_view_sql() -> &'static str {
    "CREATE VIEW pg_stat_ssi AS\n  SELECT xid, metric, value\n  FROM pg_stat_ssi_rows;"
}

/// SQL text defining a `pg_multixact` view over the row provider.
#[must_use]
pub fn pg_multixact_view_sql() -> &'static str {
    "CREATE VIEW pg_multixact AS\n  SELECT mxid, offset, member_xid, member_status\n  FROM pg_multixact_rows;"
}

#[cfg(test)]
mod tests {
    use super::{
        MultiXactRow, PgLockRow, PgStatSsiRow, pg_locks_view_sql, pg_multixact_view_sql,
        pg_stat_ssi_view_sql, render_multixact_rows, render_multixact_table, render_pg_locks_rows,
        render_pg_locks_table, render_pg_stat_ssi_rows, render_pg_stat_ssi_table,
        render_psql_table,
    };
    use crate::multixact::{MultiXactMember, MultiXactStatus, MultiXactStore};
    use crate::ssi::{LockTag, PredicateLocks};
    use crate::xid::TransactionId;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    #[test]
    fn tuple_lock_rows() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(100), LockTag::tuple(1, 2, 7)).unwrap();
        let rows = render_pg_locks_rows(&locks);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].locktype, "siread");
        assert_eq!(rows[0].relation, 1);
        assert_eq!(rows[0].page, Some(2));
        assert_eq!(rows[0].tuple, Some(7));
        assert_eq!(rows[0].mode, "SIReadLock");
        assert!(rows[0].granted);
        assert_eq!(rows[0].xid, xid(100));
        assert_eq!(rows[0].database, 0);
        assert_eq!(rows[0].pid, 0);
    }

    #[test]
    fn page_and_relation_lock_rows() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(100), LockTag::page(1, 4)).unwrap();
        locks.lock_write(xid(101), LockTag::relation(1)).unwrap();
        let rows = render_pg_locks_rows(&locks);
        assert_eq!(rows.len(), 2);
        let page = rows.iter().find(|row| row.xid == xid(100)).unwrap();
        assert_eq!(page.page, Some(4));
        assert_eq!(page.tuple, None);
        let relation = rows.iter().find(|row| row.xid == xid(101)).unwrap();
        assert_eq!(relation.page, None);
        assert_eq!(relation.tuple, None);
        assert!(rows.iter().all(|row| row.granted));
    }

    #[test]
    fn ssi_stats_after_conflict() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(100), LockTag::tuple(1, 0, 1)).unwrap();
        locks.lock_write(xid(101), LockTag::tuple(1, 0, 1)).unwrap();
        let rows = render_pg_stat_ssi_rows(&locks);
        assert!(rows.contains(&PgStatSsiRow::new(None, "conflicts", 1)));
        assert!(rows.contains(&PgStatSsiRow::new(Some(xid(100)), "out_conflicts", 1)));
        assert!(rows.contains(&PgStatSsiRow::new(Some(xid(101)), "in_conflicts", 1)));
        assert!(rows.contains(&PgStatSsiRow::new(None, "tuple_locks", 1)));
    }

    #[test]
    fn ssi_stats_after_dangerous_structure() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(100), LockTag::tuple(1, 0, 1)).unwrap();
        locks.lock_write(xid(101), LockTag::tuple(1, 0, 1)).unwrap();
        locks.lock_read(xid(101), LockTag::tuple(1, 0, 2)).unwrap();
        locks.lock_write(xid(102), LockTag::tuple(1, 0, 2)).unwrap();
        let rows = render_pg_stat_ssi_rows(&locks);
        assert!(rows.contains(&PgStatSsiRow::new(None, "dangerous_structures", 1)));
        assert!(rows.contains(&PgStatSsiRow::new(Some(xid(101)), "in_conflicts", 1)));
        assert!(rows.contains(&PgStatSsiRow::new(Some(xid(101)), "out_conflicts", 1)));
    }

    #[test]
    fn multixact_rows_render_members_and_offsets() {
        let store = MultiXactStore::in_memory();
        let id = store
            .create(&[
                MultiXactMember::new(xid(10), MultiXactStatus::Share),
                MultiXactMember::new(xid(11), MultiXactStatus::Update),
            ])
            .unwrap();
        let rows = render_multixact_rows(&store, &[id]);
        assert_eq!(
            rows,
            vec![MultiXactRow {
                mxid: id,
                members: vec![
                    (xid(10), MultiXactStatus::Share),
                    (xid(11), MultiXactStatus::Update)
                ],
                offset: Some(0),
            }]
        );
    }

    #[test]
    fn multixact_rows_for_missing_id() {
        let store = MultiXactStore::in_memory();
        let rows = render_multixact_rows(&store, &[crate::multixact::MultiXactId::from_u32(9)]);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].members.is_empty());
        assert_eq!(rows[0].offset, None);
    }

    #[test]
    fn pg_locks_table_golden() {
        let rows = [PgLockRow {
            locktype: "siread",
            database: 0,
            relation: 1,
            page: Some(2),
            tuple: Some(7),
            virtualxid: None,
            mode: "SIReadLock",
            granted: true,
            pid: 0,
            xid: xid(100),
        }];
        let text = render_pg_locks_table(&rows);
        let expected = "\
locktype | database | relation | page | tuple | virtualxid | mode       | granted | pid | xid
---------+----------+----------+------+-------+------------+------------+---------+-----+----
siread   | 0        | 1        | 2    | 7     |            | SIReadLock | t       | 0   | 100
(1 row)
";
        assert_eq!(text, expected);
    }

    #[test]
    fn empty_tables_render_headers_and_zero_rows() {
        let text = render_pg_locks_table(&[]);
        assert!(text.contains("locktype"));
        assert!(text.ends_with("(0 rows)\n"));
        let text = render_pg_stat_ssi_table(&[]);
        assert!(text.contains("metric"));
        assert!(text.ends_with("(0 rows)\n"));
        let text = render_multixact_table(&[]);
        assert!(text.contains("mxid"));
        assert!(text.ends_with("(0 rows)\n"));
    }

    #[test]
    fn multixact_table_golden() {
        let rows = [MultiXactRow {
            mxid: crate::multixact::MultiXactId::from_u32(1),
            members: vec![(xid(10), MultiXactStatus::Share)],
            offset: Some(0),
        }];
        let expected = "\
mxid | offset | members
-----+--------+---------
1    | 0      | 10 share
(1 row)
";
        assert_eq!(render_multixact_table(&rows), expected);
    }

    #[test]
    fn view_sql_text() {
        assert!(pg_locks_view_sql().starts_with("CREATE VIEW pg_locks AS"));
        assert!(!pg_locks_view_sql().contains("SIReadLock"));
        assert!(pg_stat_ssi_view_sql().contains("pg_stat_ssi_rows"));
        assert!(pg_multixact_view_sql().contains("member_status"));
    }

    #[test]
    fn generic_renderer_aligns_columns() {
        let text = render_psql_table(
            &["a", "long"],
            &[vec!["1".into(), "x".into()], vec!["22".into(), "yy".into()]],
        );
        let expected = "\
a  | long
---+-----
1  | x
22 | yy
(2 rows)
";
        assert_eq!(text, expected);
    }
}
