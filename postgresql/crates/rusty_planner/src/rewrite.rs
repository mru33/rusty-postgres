//! View and rule rewriting.
//!
//! PostgreSQL rewrites a query before planning: `SELECT * FROM view` is
//! expanded into the view's defining query, and rules (`CREATE RULE`) can
//! replace one query with several. This module is the seam where that will
//! happen.
//!
//! **Current status:** views are *not* expanded yet. [`rewrite`] walks the
//! range table and reports a clear `0A000` error when it meets a view or
//! materialized view, instead of silently planning against the view's (empty)
//! storage. Plain tables pass through unchanged.
//!
//! The intended future implementation, matching PostgreSQL's
//! `QueryRewrite`:
//!
//! 1. look up `pg_rewrite` rows for every range-table entry;
//! 2. substitute each view reference with the view's stored `SELECT` query,
//!    pulling up its range table, target list and quals;
//! 3. apply `_RETURN` rules for views and user rules for tables, including
//!    `INSTEAD` rules that turn a `SELECT` into several statements;
//! 4. recurse until no rule remains, with a depth limit to stop cycles.

use crate::error::PlannerError;
use crate::query::Query;

/// The result of rewriting one query.
#[derive(Debug, Clone, PartialEq)]
pub struct RewriteOutcome {
    /// The rewritten query (currently always the input).
    pub query: Query,
    /// Whether any rule or view was expanded.
    pub rewritten: bool,
}

/// Rewrites a query through views and rules.
///
/// # Errors
///
/// Currently returns [`PlannerError::Unsupported`] (`0A000`) when the query
/// references a view or materialized view, because expansion is not
/// implemented yet. Future versions return errors for rule recursion or
/// missing rule definitions here.
pub fn rewrite(query: Query) -> Result<RewriteOutcome, PlannerError> {
    for entry in query.rtable() {
        if matches!(
            entry.relkind,
            rusty_catalog::RelKind::View | rusty_catalog::RelKind::MaterializedView
        ) {
            return Err(PlannerError::unsupported(format!(
                "view \"{}\" expansion (query rewriting is a stub)",
                entry.relation_name
            )));
        }
    }
    Ok(RewriteOutcome {
        query,
        rewritten: false,
    })
}

#[cfg(test)]
mod tests {
    use super::rewrite;
    use crate::query::{JoinTree, Query, RangeTblEntry, ResolvedColumn, SelectQuery};
    use rusty_catalog::{Oid, RelKind};

    fn rte(relkind: RelKind) -> RangeTblEntry {
        RangeTblEntry {
            rte_index: 1,
            alias: "t".to_owned(),
            relation_name: "t".to_owned(),
            namespace_name: "public".to_owned(),
            relation_oid: Oid::new(16_384),
            relkind,
            columns: vec![ResolvedColumn {
                name: "id".to_owned(),
                attnum: 1,
                type_oid: 23,
                not_null: false,
                hidden_from_star: false,
            }],
        }
    }

    fn query(relkind: RelKind) -> Query {
        Query::Select(SelectQuery {
            rtable: vec![rte(relkind)],
            jointree: JoinTree::RangeTblRef(1),
            target_list: Vec::new(),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            sort_clause: Vec::new(),
            limit: None,
            offset: None,
            distinct: false,
        })
    }

    #[test]
    fn tables_pass_through() {
        let outcome = rewrite(query(RelKind::Table)).unwrap();
        assert!(!outcome.rewritten);
        assert_eq!(outcome.query, query(RelKind::Table));
    }

    #[test]
    fn views_are_rejected_with_a_clear_error() {
        let err = rewrite(query(RelKind::View)).unwrap_err();
        assert_eq!(err.code(), "0A000");
        assert!(err.to_string().contains("view \"t\" expansion"));
    }
}
