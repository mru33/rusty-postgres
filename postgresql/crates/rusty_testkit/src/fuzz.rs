//! Seeded, grammar-aware SQL generation for differential testing.
//!
//! [`SqlFuzzer`] is fully deterministic for a given seed and call sequence: it
//! uses a small in-house SplitMix64 generator and never consults the clock,
//! the environment or the filesystem. The fixed fixture schema in
//! [`SCHEMA_SQL`] has typed tables with NULLs, duplicates and one empty table,
//! so generated expressions have realistic columns to work with.
//!
//! The generated SQL is aimed at a parser, not at a particular planner: it
//! covers projections, predicates, joins, grouping, ordering, limits, set
//! operations, subqueries, CTEs, window functions, DML and DDL. Whether a
//! statement is semantically valid depends on the server; both servers in a
//! differential run receive the same script, so their answers (including
//! errors) are comparable.
//!
//! # Example
//!
//! ```
//! use rusty_testkit::fuzz::SqlFuzzer;
//!
//! let first = SqlFuzzer::new(7).generate_script();
//! let second = SqlFuzzer::new(7).generate_script();
//! assert_eq!(first, second);
//! ```

use std::fmt::Write as _;

/// The fixed fixture schema emitted at the start of every generated script.
///
/// It is re-runnable: each table is dropped before being recreated. The
/// inserted rows deliberately contain NULLs and duplicate keys, and
/// `fuzz_empty` has no rows at all.
pub const SCHEMA_SQL: &str = "\
DROP TABLE IF EXISTS fuzz_int;
DROP TABLE IF EXISTS fuzz_text;
DROP TABLE IF EXISTS fuzz_empty;
DROP TABLE IF EXISTS fuzz_dup;
CREATE TABLE fuzz_int (id int NOT NULL, a int, b int, c bigint, flag boolean, label text);
CREATE TABLE fuzz_text (id int NOT NULL, s text, t text, n numeric, d date, f double precision, flag boolean);
CREATE TABLE fuzz_empty (id int, x int, s text);
CREATE TABLE fuzz_dup (id int, k int, v text);
INSERT INTO fuzz_int VALUES (1, 10, NULL, 100, TRUE, 'one'), (2, 20, 5, 200, FALSE, 'two'), (3, NULL, 5, NULL, NULL, NULL), (1, 10, 10, 100, TRUE, 'dup');
INSERT INTO fuzz_text VALUES (1, 'alpha', 'x', 1.5, DATE '2020-01-01', 1.25, TRUE), (2, NULL, 'y', NULL, DATE '1999-12-31', NULL, FALSE), (3, 'beta', NULL, 2.75, NULL, 0.5, NULL);
INSERT INTO fuzz_dup VALUES (1, 1, 'a'), (1, 1, 'a'), (2, 2, 'b'), (NULL, NULL, NULL);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueType {
    Int,
    BigInt,
    Numeric,
    Double,
    Text,
    Bool,
    Date,
}

#[derive(Debug, Clone, Copy)]
struct Column {
    name: &'static str,
    ty: ValueType,
}

const FUZZ_INT_COLUMNS: &[Column] = &[
    Column {
        name: "id",
        ty: ValueType::Int,
    },
    Column {
        name: "a",
        ty: ValueType::Int,
    },
    Column {
        name: "b",
        ty: ValueType::Int,
    },
    Column {
        name: "c",
        ty: ValueType::BigInt,
    },
    Column {
        name: "flag",
        ty: ValueType::Bool,
    },
    Column {
        name: "label",
        ty: ValueType::Text,
    },
];

const FUZZ_TEXT_COLUMNS: &[Column] = &[
    Column {
        name: "id",
        ty: ValueType::Int,
    },
    Column {
        name: "s",
        ty: ValueType::Text,
    },
    Column {
        name: "t",
        ty: ValueType::Text,
    },
    Column {
        name: "n",
        ty: ValueType::Numeric,
    },
    Column {
        name: "d",
        ty: ValueType::Date,
    },
    Column {
        name: "f",
        ty: ValueType::Double,
    },
    Column {
        name: "flag",
        ty: ValueType::Bool,
    },
];

const FUZZ_EMPTY_COLUMNS: &[Column] = &[
    Column {
        name: "id",
        ty: ValueType::Int,
    },
    Column {
        name: "x",
        ty: ValueType::Int,
    },
    Column {
        name: "s",
        ty: ValueType::Text,
    },
];

const FUZZ_DUP_COLUMNS: &[Column] = &[
    Column {
        name: "id",
        ty: ValueType::Int,
    },
    Column {
        name: "k",
        ty: ValueType::Int,
    },
    Column {
        name: "v",
        ty: ValueType::Text,
    },
];

struct Table {
    name: &'static str,
    columns: &'static [Column],
}

const TABLES: &[Table] = &[
    Table {
        name: "fuzz_int",
        columns: FUZZ_INT_COLUMNS,
    },
    Table {
        name: "fuzz_text",
        columns: FUZZ_TEXT_COLUMNS,
    },
    Table {
        name: "fuzz_empty",
        columns: FUZZ_EMPTY_COLUMNS,
    },
    Table {
        name: "fuzz_dup",
        columns: FUZZ_DUP_COLUMNS,
    },
];

/// A literal that is type-appropriate for a schema column, if known.
pub(crate) fn column_literal(name: &str) -> Option<&'static str> {
    for table in TABLES {
        for column in table.columns {
            if column.name == name {
                return Some(match column.ty {
                    ValueType::Int | ValueType::BigInt => "0",
                    ValueType::Numeric | ValueType::Double => "0.0",
                    ValueType::Text => "'x'",
                    ValueType::Bool => "TRUE",
                    ValueType::Date => "DATE '2020-01-01'",
                });
            }
        }
    }
    None
}

/// Whether `name` is a column in the fixture schema.
pub(crate) fn is_column_name(name: &str) -> bool {
    TABLES
        .iter()
        .any(|table| table.columns.iter().any(|column| column.name == name))
}

/// SplitMix64: tiny, fast and good enough for fuzzing.
#[derive(Debug, Clone)]
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() % upper as u64) as usize
        }
    }

    fn one_in(&mut self, n: usize) -> bool {
        n > 0 && self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

#[derive(Debug, Clone)]
struct AvailableColumn {
    qualifier: String,
    column: Column,
}

struct FromClause {
    sql: String,
    columns: Vec<AvailableColumn>,
}

fn available_columns(table: &Table, qualifier: &str) -> Vec<AvailableColumn> {
    table
        .columns
        .iter()
        .map(|column| AvailableColumn {
            qualifier: qualifier.to_string(),
            column: *column,
        })
        .collect()
}

/// Deterministic SQL generator over a fixed fixture schema.
#[derive(Debug, Clone)]
pub struct SqlFuzzer {
    rng: Rng,
    seed: u64,
    counter: usize,
}

impl SqlFuzzer {
    /// Create a generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
            seed,
            counter: 0,
        }
    }

    /// The seed this generator was created with.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The built-in fixture schema.
    pub fn schema(&self) -> &'static str {
        SCHEMA_SQL
    }

    /// Generate a script with the default number of statements.
    pub fn generate_script(&mut self) -> String {
        self.generate_script_with_statements(6)
    }

    /// Generate `statements` statements preceded by the built-in schema.
    pub fn generate_script_with_statements(&mut self, statements: usize) -> String {
        self.generate_script_with_schema(SCHEMA_SQL, statements)
    }

    /// Generate `statements` statements preceded by `schema`.
    ///
    /// The schema text is emitted verbatim; callers that supply their own
    /// schema are responsible for defining the fixture tables the generator
    /// references.
    pub fn generate_script_with_schema(&mut self, schema: &str, statements: usize) -> String {
        let mut sql = String::from(schema);
        if !sql.ends_with('\n') {
            sql.push('\n');
        }
        for _ in 0..statements.max(1) {
            sql.push_str(&self.generate_statement());
            sql.push('\n');
        }
        sql
    }

    /// Generate one complete statement, including its trailing semicolon.
    pub fn generate_statement(&mut self) -> String {
        let mut statement = match self.rng.below(100) {
            0..=54 => self.select_statement(0),
            55..=64 => self.insert_statement(),
            65..=74 => self.update_statement(),
            75..=82 => self.delete_statement(),
            83..=91 => self.select_statement(1),
            _ => self.extra_ddl(),
        };
        while statement.ends_with(';') {
            statement.pop();
        }
        statement.push(';');
        statement
    }

    // -- statements -------------------------------------------------------

    fn select_statement(&mut self, depth: usize) -> String {
        if depth < 2 && self.rng.one_in(8) {
            let name = self.fresh_name("cte");
            let inner = self.select_core(depth + 1);
            let outer = self.select_core(depth + 1);
            format!("WITH {name} AS ({inner}) {outer}")
        } else {
            self.select_core(depth)
        }
    }

    fn select_core(&mut self, depth: usize) -> String {
        let left = self.simple_select(depth);
        if depth < 2 && self.rng.one_in(5) {
            let operator = self
                .rng
                .pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
            let right = self.simple_select(depth + 1);
            format!("({left}) {operator} ({right})")
        } else {
            left
        }
    }

    fn simple_select(&mut self, depth: usize) -> String {
        let from = self.build_from_clause(depth);
        let mut sql = String::from("SELECT ");
        if self.rng.one_in(10) {
            sql.push_str("DISTINCT ");
        }
        let items = 1 + self.rng.below(3);
        for index in 0..items {
            if index > 0 {
                sql.push_str(", ");
            }
            if index == 0 && self.rng.one_in(20) {
                sql.push('*');
                continue;
            }
            sql.push_str(&self.expr(&from.columns, depth, 3));
            if self.rng.one_in(3) {
                let _ = write!(sql, " AS c{index}");
            }
        }
        sql.push_str(" FROM ");
        sql.push_str(&from.sql);
        if self.rng.one_in(2) {
            sql.push_str(" WHERE ");
            sql.push_str(&self.bool_expr(&from.columns, depth, 3));
        }
        if self.rng.one_in(4) {
            sql.push_str(" GROUP BY ");
            for index in 0..1 + self.rng.below(2) {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&self.expr(&from.columns, depth, 1));
            }
            if self.rng.one_in(4) {
                sql.push_str(" HAVING ");
                sql.push_str(&self.bool_expr(&from.columns, depth, 2));
            }
        }
        if self.rng.one_in(5) {
            sql.push_str(" ORDER BY ");
            for index in 0..1 + self.rng.below(2) {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&self.expr(&from.columns, depth, 1));
                if self.rng.one_in(2) {
                    sql.push_str(if self.rng.one_in(2) { " ASC" } else { " DESC" });
                }
                if self.rng.one_in(5) {
                    sql.push_str(" NULLS LAST");
                }
            }
        }
        if self.rng.one_in(5) {
            let _ = write!(sql, " LIMIT {}", 1 + self.rng.below(10));
            if self.rng.one_in(3) {
                let _ = write!(sql, " OFFSET {}", self.rng.below(5));
            }
        }
        sql
    }

    fn build_from_clause(&mut self, depth: usize) -> FromClause {
        let first = self.rng.pick(TABLES);
        if depth < 2 && self.rng.one_in(3) {
            let second = self.rng.pick(TABLES);
            let mut columns = available_columns(first, "t1");
            columns.extend(available_columns(second, "t2"));
            let join =
                self.rng
                    .pick(&["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "INNER JOIN"]);
            let condition = self.bool_expr(&columns, depth + 1, 2);
            FromClause {
                sql: format!(
                    "{} AS t1 {join} {} AS t2 ON {condition}",
                    first.name, second.name
                ),
                columns,
            }
        } else {
            FromClause {
                sql: format!("{} AS t1", first.name),
                columns: available_columns(first, "t1"),
            }
        }
    }

    fn insert_statement(&mut self) -> String {
        let table = self.rng.pick(TABLES);
        let columns = available_columns(table, "t1");
        let mut sql = format!("INSERT INTO {} (", table.name);
        let column_count = 1 + self.rng.below(table.columns.len().min(3));
        for (index, column) in columns.iter().take(column_count).enumerate() {
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push_str(column.column.name);
        }
        sql.push_str(if self.rng.one_in(2) {
            ") VALUES ("
        } else {
            ") SELECT "
        });
        if self.rng.below(2) == 0 && sql.ends_with("VALUES (") {
            for (index, column) in columns.iter().take(column_count).enumerate() {
                if index > 0 {
                    sql.push_str(", ");
                }
                let literal = self.literal_of_type(column.column.ty);
                sql.push_str(&literal);
            }
            sql.push(')');
        } else if sql.ends_with("VALUES (") {
            for index in 0..column_count {
                if index > 0 {
                    sql.push_str(", ");
                }
                let value = self.expr(&columns, 1, 2);
                sql.push_str(&value);
            }
            sql.push(')');
        } else {
            for index in 0..column_count {
                if index > 0 {
                    sql.push_str(", ");
                }
                let value = self.expr(&columns, 1, 2);
                sql.push_str(&value);
            }
            let _ = write!(sql, " FROM {} AS t1", table.name);
            if self.rng.one_in(2) {
                sql.push_str(" WHERE ");
                let condition = self.bool_expr(&columns, 1, 2);
                sql.push_str(&condition);
            }
        }
        sql
    }

    fn update_statement(&mut self) -> String {
        let table = self.rng.pick(TABLES);
        let columns = available_columns(table, "t1");
        let assignment = self.rng.pick(table.columns);
        let value = self.expr(&columns, 1, 2);
        let mut sql = format!(
            "UPDATE {} AS t1 SET {} = {value}",
            table.name, assignment.name
        );
        if self.rng.one_in(4) {
            sql.push_str(", ");
            let second = self.rng.pick(table.columns);
            let value = self.expr(&columns, 1, 1);
            sql.push_str(second.name);
            sql.push_str(" = ");
            sql.push_str(&value);
        }
        sql.push_str(" WHERE ");
        let condition = self.bool_expr(&columns, 1, 2);
        sql.push_str(&condition);
        sql
    }

    fn delete_statement(&mut self) -> String {
        let table = self.rng.pick(TABLES);
        let columns = available_columns(table, "t1");
        let condition = self.bool_expr(&columns, 1, 2);
        format!("DELETE FROM {} AS t1 WHERE {condition}", table.name)
    }

    fn extra_ddl(&mut self) -> String {
        let name = self.fresh_name("fuzz_gen");
        match self.rng.below(4) {
            0 => format!("CREATE TABLE {name} (id int, v text)"),
            1 => format!("CREATE INDEX {name}_idx ON fuzz_dup (k)"),
            2 => "TRUNCATE fuzz_dup".to_string(),
            _ => format!("DROP TABLE IF EXISTS {name}"),
        }
    }

    // -- expressions ------------------------------------------------------

    fn expr(&mut self, columns: &[AvailableColumn], depth: usize, fuel: usize) -> String {
        if fuel == 0 || columns.is_empty() && self.rng.one_in(2) {
            return self.leaf(columns);
        }
        match self.rng.below(28) {
            0..=2 => format!(
                "({} + {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            3 => format!(
                "({} - {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            4 => format!(
                "({} * {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            5 => format!(
                "({} / NULLIF({}, 0))",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            6 => format!(
                "({} % NULLIF({}, 0))",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            7..=10 => format!(
                "({} {} {})",
                self.expr(columns, depth, fuel - 1),
                self.rng.pick(&["=", "<>", "<", "<=", ">", ">="]),
                self.expr(columns, depth, fuel - 1)
            ),
            11 => self.bool_expr(columns, depth, fuel - 1),
            12 => format!("({} IS NULL)", self.expr(columns, depth, fuel - 1)),
            13 => format!("({} IS NOT NULL)", self.expr(columns, depth, fuel - 1)),
            14 => {
                let value = self.expr(columns, depth, fuel - 1);
                let first = self.literal();
                let second = self.literal();
                let negated = if self.rng.one_in(4) { "NOT " } else { "" };
                format!("({value} {negated}IN ({first}, {second}))")
            }
            15 => format!(
                "({} BETWEEN {} AND {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            16 => {
                let pattern = self.rng.pick(&["'a%'", "'%b%'", "'x_'", "''"]);
                let negated = if self.rng.one_in(5) { "NOT " } else { "" };
                format!(
                    "({} {negated}LIKE {pattern})",
                    self.expr(columns, depth, fuel - 1)
                )
            }
            17 => self.case_expr(columns, depth, fuel - 1),
            18 => format!(
                "COALESCE({}, {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            19 => self.aggregate(columns, depth, fuel - 1),
            20 => self.window(columns, depth, fuel - 1),
            21 if depth < 2 => self.scalar_subquery(depth + 1),
            22 => format!(
                "CAST({} AS {})",
                self.expr(columns, depth, fuel - 1),
                self.rng
                    .pick(&["int", "bigint", "numeric", "text", "boolean", "date"])
            ),
            23 => format!(
                "NULLIF({}, {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            24 => format!(
                "GREATEST({}, {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            25 => format!(
                "LEAST({}, {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            26 => self.simple_function(columns, depth, fuel - 1),
            _ => self.leaf(columns),
        }
    }

    fn bool_expr(&mut self, columns: &[AvailableColumn], depth: usize, fuel: usize) -> String {
        if fuel == 0 {
            return format!("({} IS NOT NULL)", self.expr(columns, depth, 0));
        }
        match self.rng.below(10) {
            0..=2 => format!(
                "({} AND {})",
                self.bool_expr(columns, depth, fuel - 1),
                self.bool_expr(columns, depth, fuel - 1)
            ),
            3..=4 => format!(
                "({} OR {})",
                self.bool_expr(columns, depth, fuel - 1),
                self.bool_expr(columns, depth, fuel - 1)
            ),
            5 => format!("(NOT ({}))", self.bool_expr(columns, depth, fuel - 1)),
            6 => format!("({} IS NULL)", self.expr(columns, depth, fuel - 1)),
            7 => format!(
                "({} IS NOT DISTINCT FROM {})",
                self.expr(columns, depth, fuel - 1),
                self.expr(columns, depth, fuel - 1)
            ),
            8 if depth < 2 => format!(
                "EXISTS (SELECT 1 FROM {} WHERE {})",
                self.rng.pick(TABLES).name,
                self.bool_expr(columns, depth + 1, fuel - 1)
            ),
            _ => format!(
                "({} {} {})",
                self.expr(columns, depth, fuel - 1),
                self.rng.pick(&["=", "<>", "<", "<=", ">", ">="]),
                self.expr(columns, depth, fuel - 1)
            ),
        }
    }

    fn leaf(&mut self, columns: &[AvailableColumn]) -> String {
        if !columns.is_empty() && !self.rng.one_in(3) {
            let available = self.rng.pick(columns);
            if self.rng.one_in(4) {
                available.column.name.to_string()
            } else {
                format!("{}.{}", available.qualifier, available.column.name)
            }
        } else {
            self.literal()
        }
    }

    fn literal(&mut self) -> String {
        match self.rng.below(14) {
            0 => format!("{}", self.rng.below(100)),
            1 => format!("-{}", self.rng.below(50)),
            2 => format!("{}.{}", self.rng.below(100), self.rng.below(100)),
            3 => self
                .rng
                .pick(&["'abc'", "'a%'", "''", "'it''s'"])
                .to_string(),
            4 => "NULL".to_string(),
            5 => self.rng.pick(&["TRUE", "FALSE"]).to_string(),
            6 => format!(
                "DATE '{}'",
                self.rng.pick(&["2020-01-01", "1999-12-31", "2000-02-29"])
            ),
            7 => format!(
                "TIMESTAMP '{} 12:34:56'",
                self.rng.pick(&["2020-01-01", "1999-12-31"])
            ),
            8 => "INTERVAL '1 day'".to_string(),
            9 => format!("{}::int", self.rng.below(10)),
            10 => format!("CAST({} AS text)", self.rng.below(10)),
            11 => format!("{}", self.rng.below(10)),
            12 => self.rng.pick(&["1.5", "0", "-1", "2.0"]).to_string(),
            _ => format!("{}", self.rng.below(1000)),
        }
    }

    fn literal_of_type(&mut self, ty: ValueType) -> String {
        match ty {
            ValueType::Int | ValueType::BigInt => format!("{}", self.rng.below(100)),
            ValueType::Numeric | ValueType::Double => {
                format!("{}.{}", self.rng.below(100), self.rng.below(10))
            }
            ValueType::Text => self.rng.pick(&["'a'", "'b'", "NULL", "''"]).to_string(),
            ValueType::Bool => self.rng.pick(&["TRUE", "FALSE", "NULL"]).to_string(),
            ValueType::Date => "DATE '2020-01-01'".to_string(),
        }
    }

    fn case_expr(&mut self, columns: &[AvailableColumn], depth: usize, fuel: usize) -> String {
        let mut sql = String::from("CASE");
        for _ in 0..1 + self.rng.below(2) {
            let _ = write!(
                sql,
                " WHEN {} THEN {}",
                self.bool_expr(columns, depth, fuel.min(2)),
                self.expr(columns, depth, fuel.min(2))
            );
        }
        sql.push_str(" ELSE ");
        sql.push_str(&self.expr(columns, depth, fuel.min(2)));
        sql.push_str(" END");
        sql
    }

    fn aggregate(&mut self, columns: &[AvailableColumn], depth: usize, fuel: usize) -> String {
        let function = self.rng.pick(&["count", "sum", "avg", "min", "max"]);
        let mut sql = if *function == "count" && self.rng.one_in(3) {
            "count(*)".to_string()
        } else {
            format!("{function}({})", self.expr(columns, depth, fuel.min(2)))
        };
        if self.rng.one_in(4) {
            let _ = write!(sql, " FILTER (WHERE {})", self.bool_expr(columns, depth, 1));
        }
        sql
    }

    fn window(&mut self, columns: &[AvailableColumn], depth: usize, fuel: usize) -> String {
        let function = self
            .rng
            .pick(&["row_number()", "rank()", "dense_rank()", "count(*)"]);
        let mut sql = format!("{function} OVER (");
        let mut needs_separator = false;
        if self.rng.one_in(2) {
            let _ = write!(
                sql,
                "PARTITION BY {}",
                self.expr(columns, depth, fuel.min(1))
            );
            needs_separator = true;
        }
        if self.rng.one_in(2) || !needs_separator {
            if needs_separator {
                sql.push(' ');
            }
            let _ = write!(sql, "ORDER BY {}", self.expr(columns, depth, fuel.min(1)));
        }
        sql.push(')');
        sql
    }

    fn scalar_subquery(&mut self, depth: usize) -> String {
        let table = self.rng.pick(TABLES);
        let columns = table
            .columns
            .iter()
            .map(|column| AvailableColumn {
                qualifier: "s1".to_string(),
                column: *column,
            })
            .collect::<Vec<_>>();
        let projection = self.expr(&columns, depth + 1, 1);
        let mut sql = format!("(SELECT {projection} FROM {} AS s1", table.name);
        if self.rng.one_in(2) {
            sql.push_str(" WHERE ");
            sql.push_str(&self.bool_expr(&columns, depth + 1, 1));
        }
        if self.rng.one_in(3) {
            sql.push_str(" LIMIT 1");
        }
        sql.push(')');
        sql
    }

    fn simple_function(
        &mut self,
        columns: &[AvailableColumn],
        depth: usize,
        fuel: usize,
    ) -> String {
        let function = self
            .rng
            .pick(&["abs", "lower", "upper", "length", "round", "date_trunc"]);
        match *function {
            "date_trunc" => format!(
                "date_trunc('day', {})",
                self.expr(columns, depth, fuel.min(1))
            ),
            "round" => format!(
                "round({}, {})",
                self.expr(columns, depth, fuel.min(1)),
                self.rng.below(3)
            ),
            _ => format!("{function}({})", self.expr(columns, depth, fuel.min(2))),
        }
    }

    fn fresh_name(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_{}", self.counter)
    }
}

impl Default for SqlFuzzer {
    fn default() -> Self {
        Self::new(0)
    }
}
