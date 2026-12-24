//! View and rule rewriting.
//!
//! PostgreSQL rewrites a query before planning: `SELECT * FROM view` expands
//! into the view's defining query, and rules (`CREATE RULE`) can replace one
//! query with several. This module is the seam where that work belongs.
//!
//! **Current behavior:** views are not expanded. [`rewrite`] walks the range
//! table and reports a clear `0A000` error when it meets a view or
//! materialized view, instead of silently planning against the view's (empty)
//! storage. Plain tables pass through unchanged.
//!
//! A complete implementation follows PostgreSQL's `QueryRewrite`: look up
//! `pg_rewrite` rows for every range-table entry, substitute each view
//! reference with the view's stored `SELECT` query (pulling up its range
//! table, target list and quals), apply `_RETURN` rules for views and user
//! rules for tables including `INSTEAD` rules, and recurse with a depth limit
//! to stop cycles.

use crate::error::PlannerError;
use crate::query::Query;

/// The result of rewriting one query.
#[derive(Debug, Clone, PartialEq)]
pub struct RewriteOutcome {
    /// The rewritten query (unchanged when no rule applies).
    pub query: Query,
    /// Whether any rule or view was expanded.
    pub rewritten: bool,
}

/// Rewrites a query through views and rules.
///
/// # Errors
///
/// Returns [`PlannerError::Unsupported`] (`0A000`) when the query references
/// a view or materialized view, because expansion is not implemented. Rule
/// recursion and missing rule definitions will report errors here as well.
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
            subquery: None,
            cte: None,
        }
    }

    fn query(relkind: RelKind) -> Query {
        Query::Select(SelectQuery {
            rtable: vec![rte(relkind)],
            jointree: JoinTree::RangeTblRef(1),
            target_list: Vec::new(),
            where_clause: None,
            group_by: Vec::new(),
            grouping_sets: Vec::new(),
            having: None,
            sort_clause: Vec::new(),
            limit: None,
            offset: None,
            distinct: false,
            distinct_on: Vec::new(),
            set_op: None,
            values: None,
            ctes: Vec::new(),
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
