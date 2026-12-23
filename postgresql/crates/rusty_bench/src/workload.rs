//! SQL scripts and built-in workloads.

use std::fmt;
use std::path::Path;

use crate::BenchError;

/// A SQL script split into individual statements.
///
/// Statements are separated by semicolons that are not inside string
/// literals, quoted identifiers, dollar-quoted bodies or comments. `--` line
/// comments and (nested) `/* */` block comments are removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    statements: Vec<String>,
}

impl Script {
    /// Splits `text` into statements.
    ///
    /// An unterminated string, identifier, dollar quote or block comment is a
    /// [`BenchError::Parse`] error.
    pub fn parse(text: &str) -> Result<Self, BenchError> {
        let chars: Vec<char> = text.chars().collect();
        let mut statements = Vec::new();
        let mut current = String::new();
        let mut index = 0;

        while index < chars.len() {
            let ch = chars[index];
            match ch {
                '\'' => {
                    index = copy_quoted(&chars, index, '\'', &mut current)?;
                }
                '"' => {
                    index = copy_quoted(&chars, index, '"', &mut current)?;
                }
                '-' if chars.get(index + 1) == Some(&'-') => {
                    index += 2;
                    while index < chars.len() && chars[index] != '\n' {
                        index += 1;
                    }
                    current.push(' ');
                }
                '/' if chars.get(index + 1) == Some(&'*') => {
                    index = skip_block_comment(&chars, index)?;
                    current.push(' ');
                }
                '$' => {
                    if let Some((end, body)) = dollar_quote(&chars, index)? {
                        current.push_str(&body);
                        index = end;
                    } else {
                        current.push('$');
                        index += 1;
                    }
                }
                ';' => {
                    let statement = current.trim();
                    if !statement.is_empty() {
                        statements.push(statement.to_owned());
                    }
                    current.clear();
                    index += 1;
                }
                _ => {
                    current.push(ch);
                    index += 1;
                }
            }
        }

        let statement = current.trim();
        if !statement.is_empty() {
            statements.push(statement.to_owned());
        }
        Ok(Self { statements })
    }

    /// Reads and parses a script file.
    pub fn from_path(path: &Path) -> Result<Self, BenchError> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    /// The statements, in order.
    pub fn statements(&self) -> &[String] {
        &self.statements
    }

    /// Whether the script has no statements.
    pub fn is_empty(&self) -> bool {
        self.statements.is_empty()
    }

    /// Reassembles the statements into one simple-query string.
    pub fn as_sql(&self) -> String {
        let mut sql = String::new();
        for statement in &self.statements {
            sql.push_str(statement);
            sql.push_str(";\n");
        }
        sql
    }
}

fn copy_quoted(
    chars: &[char],
    start: usize,
    quote: char,
    out: &mut String,
) -> Result<usize, BenchError> {
    out.push(quote);
    let mut index = start + 1;
    loop {
        let Some(&ch) = chars.get(index) else {
            return Err(BenchError::Parse(format!(
                "unterminated {} literal",
                if quote == '\'' {
                    "string"
                } else {
                    "identifier"
                }
            )));
        };
        out.push(ch);
        index += 1;
        if ch == quote {
            if chars.get(index) == Some(&quote) {
                out.push(quote);
                index += 1;
            } else {
                return Ok(index);
            }
        }
    }
}

fn skip_block_comment(chars: &[char], start: usize) -> Result<usize, BenchError> {
    let mut index = start + 2;
    let mut depth = 1u32;
    while depth > 0 {
        if index >= chars.len() {
            return Err(BenchError::Parse("unterminated block comment".to_owned()));
        }
        if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
            depth += 1;
            index += 2;
        } else if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
            depth -= 1;
            index += 2;
        } else {
            index += 1;
        }
    }
    Ok(index)
}

/// If a dollar-quoted string starts at `start`, returns its end and contents.
fn dollar_quote(chars: &[char], start: usize) -> Result<Option<(usize, String)>, BenchError> {
    let mut tag_end = start + 1;
    while tag_end < chars.len() && (chars[tag_end].is_ascii_alphanumeric() || chars[tag_end] == '_')
    {
        tag_end += 1;
    }
    if chars.get(tag_end) != Some(&'$') {
        return Ok(None);
    }

    let mut pattern = vec!['$'];
    pattern.extend_from_slice(&chars[start + 1..tag_end]);
    pattern.push('$');

    if let Some(close) = find_subsequence(chars, tag_end + 1, &pattern) {
        let end = close + pattern.len();
        Ok(Some((end, chars[start..end].iter().collect())))
    } else {
        Err(BenchError::Parse(
            "unterminated dollar-quoted string".to_owned(),
        ))
    }
}

fn find_subsequence(haystack: &[char], start: usize, needle: &[char]) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

/// A deterministic xorshift64* generator.
#[derive(Clone, Debug)]
pub(crate) struct Rng {
    state: u64,
}

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Inclusive range.
    pub(crate) fn range(&mut self, low: u64, high: u64) -> u64 {
        if high <= low {
            return low;
        }
        low + self.next_u64() % (high - low + 1)
    }
}

/// The values bound into one TPC-B-like transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TpcbParams {
    /// Account id.
    pub aid: u64,
    /// Branch id.
    pub bid: u64,
    /// Teller id.
    pub tid: u64,
    /// Balance change.
    pub delta: i64,
}

/// Renders one TPC-B-like transaction, modelled on `pgbench`.
pub fn tpcb_transaction_sql(params: TpcbParams) -> String {
    let TpcbParams {
        aid,
        bid,
        tid,
        delta,
    } = params;
    format!(
        "BEGIN;\n\
         UPDATE pgbench_accounts SET abalance = abalance + {delta} WHERE aid = {aid};\n\
         SELECT abalance FROM pgbench_accounts WHERE aid = {aid};\n\
         UPDATE pgbench_tellers SET tbalance = tbalance + {delta} WHERE tid = {tid};\n\
         UPDATE pgbench_branches SET bbalance = bbalance + {delta} WHERE bid = {bid};\n\
         INSERT INTO pgbench_history (tid, bid, aid, delta, mtime) \
         VALUES ({tid}, {bid}, {aid}, {delta}, '2026-01-01 00:00:00');\n\
         COMMIT;"
    )
}

/// The TPC-B-like schema and seed statements for `scale`.
///
/// One scale unit is 100,000 accounts, 10 tellers and 1 branch, matching
/// `pgbench`'s default scale.
pub fn tpcb_schema_sql(scale: u32) -> Vec<String> {
    let scale = u64::from(scale.max(1));
    let accounts = scale * 100_000;
    let tellers = scale * 10;
    vec![
        "DROP TABLE IF EXISTS pgbench_history".to_owned(),
        "DROP TABLE IF EXISTS pgbench_accounts".to_owned(),
        "DROP TABLE IF EXISTS pgbench_tellers".to_owned(),
        "DROP TABLE IF EXISTS pgbench_branches".to_owned(),
        "CREATE TABLE pgbench_branches (bid integer PRIMARY KEY, \
         bbalance integer NOT NULL DEFAULT 0, filler character(88) NOT NULL DEFAULT '')"
            .to_owned(),
        "CREATE TABLE pgbench_tellers (tid integer PRIMARY KEY, bid integer NOT NULL \
         REFERENCES pgbench_branches (bid), \
         tbalance integer NOT NULL DEFAULT 0, filler character(84) NOT NULL DEFAULT '')"
            .to_owned(),
        "CREATE TABLE pgbench_accounts (aid integer PRIMARY KEY, bid integer NOT NULL \
         REFERENCES pgbench_branches (bid), \
         abalance integer NOT NULL DEFAULT 0, filler character(84) NOT NULL DEFAULT '')"
            .to_owned(),
        "CREATE TABLE pgbench_history (tid integer, bid integer, aid integer, \
         delta integer, mtime timestamp NOT NULL)"
            .to_owned(),
        format!(
            "INSERT INTO pgbench_branches (bid) SELECT g FROM generate_series(1, {scale}) AS g"
        ),
        format!(
            "INSERT INTO pgbench_tellers (tid, bid) \
             SELECT g, ((g - 1) % {scale}) + 1 FROM generate_series(1, {tellers}) AS g"
        ),
        format!(
            "INSERT INTO pgbench_accounts (aid, bid) \
             SELECT g, ((g - 1) / 100000 % {scale}) + 1 \
             FROM generate_series(1, {accounts}) AS g"
        ),
        "CREATE INDEX pgbench_accounts_bid ON pgbench_accounts (bid)".to_owned(),
        "CREATE INDEX pgbench_tellers_bid ON pgbench_tellers (bid)".to_owned(),
    ]
}

/// A running TPC-B-like workload.
#[derive(Clone, Debug)]
pub struct TpcbWorkload {
    scale: u32,
    rng: Rng,
}

impl TpcbWorkload {
    /// Creates a workload for `scale` with a deterministic `seed`.
    pub fn new(scale: u32, seed: u64) -> Self {
        Self {
            scale: scale.max(1),
            rng: Rng::new(seed),
        }
    }

    /// Draws the parameters for the next transaction.
    ///
    /// The account's branch determines the branch id, and the teller is drawn
    /// from that branch, so the generated keys respect the schema's foreign
    /// keys.
    pub fn next_params(&mut self) -> TpcbParams {
        let scale = u64::from(self.scale);
        let aid = self.rng.range(1, scale * 100_000);
        let bid = (aid - 1) / 100_000 + 1;
        let tid = (bid - 1) * 10 + self.rng.range(1, 10);
        TpcbParams {
            aid,
            bid,
            tid,
            delta: self.rng.range(0, 10_000) as i64 - 5_000,
        }
    }

    /// Renders the next transaction.
    pub fn next_transaction(&mut self) -> String {
        tpcb_transaction_sql(self.next_params())
    }
}

/// The OLTP schema and seed statements, sized by `scale`.
pub fn oltp_schema_sql(scale: u32) -> Vec<String> {
    let rows = u64::from(scale.max(1)) * 10_000;
    vec![
        "DROP TABLE IF EXISTS oltp_kv".to_owned(),
        "CREATE TABLE oltp_kv (id integer PRIMARY KEY, value integer NOT NULL, \
         note text NOT NULL)"
            .to_owned(),
        format!(
            "INSERT INTO oltp_kv (id, value, note) \
             SELECT g, g % 1000, 'seed' FROM generate_series(1, {rows}) AS g"
        ),
    ]
}

/// A small OLTP mix: point select, update, insert and delete.
#[derive(Clone, Debug)]
pub struct OltpWorkload {
    rng: Rng,
    max_id: u64,
    next_id: u64,
    step: u8,
}

impl OltpWorkload {
    /// Creates a workload over ids `1..=rows`.
    pub fn new(rows: u64, seed: u64) -> Self {
        let max_id = rows.max(1);
        Self {
            rng: Rng::new(seed),
            max_id,
            next_id: max_id + 1,
            step: 0,
        }
    }

    /// Renders the next statement in the mix.
    pub fn next_transaction(&mut self) -> String {
        let id = self.rng.range(1, self.max_id);
        let step = self.step;
        self.step = (self.step + 1) % 4;
        match step {
            0 => format!("SELECT value FROM oltp_kv WHERE id = {id}"),
            1 => format!("UPDATE oltp_kv SET value = value + 1 WHERE id = {id}"),
            2 => {
                let next_id = self.next_id;
                self.next_id += 1;
                format!("INSERT INTO oltp_kv (id, value, note) VALUES ({next_id}, 1, 'inserted')")
            }
            _ => format!("DELETE FROM oltp_kv WHERE id = {id}"),
        }
    }
}

/// The read-only scan schema and seed statements, sized by `scale`.
pub fn scan_schema_sql(scale: u32) -> Vec<String> {
    let rows = u64::from(scale.max(1)) * 100_000;
    vec![
        "DROP TABLE IF EXISTS scan_data".to_owned(),
        "CREATE TABLE scan_data (id integer PRIMARY KEY, payload text NOT NULL, \
         amount integer NOT NULL)"
            .to_owned(),
        format!(
            "INSERT INTO scan_data (id, payload, amount) \
             SELECT g, 'payload-' || g, g % 1000 FROM generate_series(1, {rows}) AS g"
        ),
    ]
}

/// A read-only scan mix: aggregates, an ordered limit and range filters.
#[derive(Clone, Debug)]
pub struct ScanWorkload {
    rng: Rng,
    max_id: u64,
    step: u8,
}

impl ScanWorkload {
    /// Creates a workload over ids `1..=rows`.
    pub fn new(rows: u64, seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
            max_id: rows.max(1),
            step: 0,
        }
    }

    /// Renders the next read-only statement.
    pub fn next_transaction(&mut self) -> String {
        let amount = self.rng.range(0, 1000);
        let id = self.rng.range(1, self.max_id);
        let step = self.step;
        self.step = (self.step + 1) % 4;
        match step {
            0 => format!("SELECT count(*), sum(amount) FROM scan_data WHERE amount > {amount}"),
            1 => "SELECT id, amount FROM scan_data ORDER BY id LIMIT 100".to_owned(),
            2 => "SELECT avg(amount), min(amount), max(amount) FROM scan_data".to_owned(),
            _ => format!(
                "SELECT id, payload FROM scan_data WHERE id BETWEEN {id} AND {}",
                id + 10
            ),
        }
    }
}

/// A built-in workload family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinKind {
    /// TPC-B-like, modelled on `pgbench`.
    Tpcb,
    /// A small point read/write mix.
    Oltp,
    /// A read-only scan mix.
    Scan,
}

impl BuiltinKind {
    /// Parses a workload name (`tpcb`, `oltp` or `scan`).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "tpcb" | "pgbench" => Some(Self::Tpcb),
            "oltp" => Some(Self::Oltp),
            "scan" => Some(Self::Scan),
            _ => None,
        }
    }

    /// The canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tpcb => "tpcb",
            Self::Oltp => "oltp",
            Self::Scan => "scan",
        }
    }
}

impl fmt::Display for BuiltinKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A live built-in workload instance.
#[derive(Clone, Debug)]
pub struct Builtin {
    scale: u32,
    inner: BuiltinInner,
}

#[derive(Clone, Debug)]
enum BuiltinInner {
    Tpcb(TpcbWorkload),
    Oltp(OltpWorkload),
    Scan(ScanWorkload),
}

impl Builtin {
    /// Creates a workload of `kind` for `scale` and `seed`.
    pub fn new(kind: BuiltinKind, scale: u32, seed: u64) -> Self {
        let scale = scale.max(1);
        let inner = match kind {
            BuiltinKind::Tpcb => BuiltinInner::Tpcb(TpcbWorkload::new(scale, seed)),
            BuiltinKind::Oltp => {
                BuiltinInner::Oltp(OltpWorkload::new(u64::from(scale) * 10_000, seed))
            }
            BuiltinKind::Scan => {
                BuiltinInner::Scan(ScanWorkload::new(u64::from(scale) * 100_000, seed))
            }
        };
        Self { scale, inner }
    }

    /// The schema and seed statements.
    pub fn setup_sql(&self) -> Vec<String> {
        match &self.inner {
            BuiltinInner::Tpcb(workload) => tpcb_schema_sql(workload.scale),
            BuiltinInner::Oltp(_) => oltp_schema_sql(self.scale),
            BuiltinInner::Scan(_) => scan_schema_sql(self.scale),
        }
    }

    /// Renders the next transaction.
    pub fn next_transaction(&mut self) -> String {
        match &mut self.inner {
            BuiltinInner::Tpcb(workload) => workload.next_transaction(),
            BuiltinInner::Oltp(workload) => workload.next_transaction(),
            BuiltinInner::Scan(workload) => workload.next_transaction(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_splits_statements() {
        let script = Script::parse("SELECT 1; SELECT 2;\nSELECT 3").unwrap();
        assert_eq!(script.statements(), ["SELECT 1", "SELECT 2", "SELECT 3"]);
        assert_eq!(script.as_sql(), "SELECT 1;\nSELECT 2;\nSELECT 3;\n");
    }

    #[test]
    fn script_ignores_empty_statements() {
        let script = Script::parse(" ; ; SELECT 1;; ").unwrap();
        assert_eq!(script.statements(), ["SELECT 1"]);
        assert!(!script.is_empty());
        assert!(Script::parse(" -- nothing\n").unwrap().is_empty());
    }

    #[test]
    fn script_keeps_semicolons_in_strings_and_identifiers() {
        let script =
            Script::parse("INSERT INTO t VALUES ('a;b', 'it''s'); SELECT \"x;y\"").unwrap();
        assert_eq!(
            script.statements(),
            ["INSERT INTO t VALUES ('a;b', 'it''s')", "SELECT \"x;y\""]
        );
    }

    #[test]
    fn script_handles_dollar_quotes() {
        let text =
            "CREATE FUNCTION f() RETURNS int AS $body$ SELECT 1; $body$ LANGUAGE sql; SELECT 2";
        let script = Script::parse(text).unwrap();
        assert_eq!(script.statements().len(), 2);
        assert!(script.statements()[0].contains("SELECT 1;"));
        assert_eq!(script.statements()[1], "SELECT 2");
    }

    #[test]
    fn script_strips_comments() {
        let script = Script::parse(
            "SELECT 1; -- trailing ; comment\n/* block ; comment */ SELECT 2; /* nested /* x */ y */ SELECT 3",
        )
        .unwrap();
        assert_eq!(script.statements(), ["SELECT 1", "SELECT 2", "SELECT 3"]);
    }

    #[test]
    fn script_rejects_unterminated_input() {
        assert!(matches!(
            Script::parse("SELECT 'oops"),
            Err(BenchError::Parse(_))
        ));
        assert!(matches!(
            Script::parse("SELECT $tag$ oops"),
            Err(BenchError::Parse(_))
        ));
        assert!(matches!(
            Script::parse("SELECT 1 /* oops"),
            Err(BenchError::Parse(_))
        ));
    }

    #[test]
    fn rng_is_deterministic() {
        let mut left = Rng::new(7);
        let mut right = Rng::new(7);
        for _ in 0..100 {
            assert_eq!(left.next_u64(), right.next_u64());
        }
        let mut other = Rng::new(8);
        assert_ne!(Rng::new(7).next_u64(), other.next_u64());
    }

    #[test]
    fn tpcb_params_are_in_range_and_deterministic() {
        let mut workload = TpcbWorkload::new(2, 42);
        let first: Vec<TpcbParams> = (0..50).map(|_| workload.next_params()).collect();
        for params in &first {
            assert!((1..=200_000).contains(&params.aid));
            assert!((1..=2).contains(&params.bid));
            assert!((1..=20).contains(&params.tid));
            assert!((-5_000..=5_000).contains(&params.delta));
        }
        let mut replay = TpcbWorkload::new(2, 42);
        let second: Vec<TpcbParams> = (0..50).map(|_| replay.next_params()).collect();
        assert_eq!(first, second);
    }

    #[test]
    fn tpcb_params_respect_foreign_keys() {
        let mut workload = TpcbWorkload::new(3, 11);
        for _ in 0..200 {
            let params = workload.next_params();
            assert_eq!((params.aid - 1) / 100_000 + 1, params.bid, "account branch");
            assert_eq!((params.tid - 1) / 10 + 1, params.bid, "teller branch");
        }
        let schema = tpcb_schema_sql(1).join("\n");
        assert!(schema.contains("REFERENCES pgbench_branches (bid)"));
    }

    #[test]
    fn tpcb_sql_contains_the_pgbench_statements() {
        let sql = tpcb_transaction_sql(TpcbParams {
            aid: 17,
            bid: 3,
            tid: 9,
            delta: -25,
        });
        assert!(sql.starts_with("BEGIN;"));
        assert!(
            sql.contains("UPDATE pgbench_accounts SET abalance = abalance + -25 WHERE aid = 17;")
        );
        assert!(sql.contains("SELECT abalance FROM pgbench_accounts WHERE aid = 17;"));
        assert!(
            sql.contains("UPDATE pgbench_tellers SET tbalance = tbalance + -25 WHERE tid = 9;")
        );
        assert!(
            sql.contains("UPDATE pgbench_branches SET bbalance = bbalance + -25 WHERE bid = 3;")
        );
        assert!(sql.contains("INSERT INTO pgbench_history"));
        assert!(sql.ends_with("COMMIT;"));
    }

    #[test]
    fn tpcb_schema_scales() {
        let sql = tpcb_schema_sql(2);
        assert!(
            sql.iter()
                .any(|statement| statement.contains("CREATE TABLE pgbench_accounts"))
        );
        assert!(
            sql.iter()
                .any(|statement| statement.contains("generate_series(1, 200000)"))
        );
        assert!(
            sql.iter()
                .any(|statement| statement.contains("generate_series(1, 20)"))
        );
        assert!(
            sql.iter()
                .any(|statement| statement.contains("generate_series(1, 2)"))
        );
    }

    #[test]
    fn oltp_mix_cycles_through_four_operations() {
        let mut workload = OltpWorkload::new(100, 1);
        let statements: Vec<String> = (0..8).map(|_| workload.next_transaction()).collect();
        assert!(statements[0].starts_with("SELECT value"));
        assert!(statements[1].starts_with("UPDATE oltp_kv"));
        assert!(statements[2].starts_with("INSERT INTO oltp_kv"));
        assert!(statements[3].starts_with("DELETE FROM oltp_kv"));
        assert!(statements[4].starts_with("SELECT value"));
        assert!(statements[2].contains("(101,"));
        assert!(statements[6].contains("(102,"));
    }

    #[test]
    fn scan_mix_is_read_only() {
        let mut workload = ScanWorkload::new(1000, 5);
        let statements: Vec<String> = (0..8).map(|_| workload.next_transaction()).collect();
        for statement in &statements {
            assert!(statement.starts_with("SELECT"), "{statement}");
        }
        assert!(statements[0].contains("count(*)"));
        assert!(statements[1].contains("ORDER BY id LIMIT 100"));
        assert!(statements[2].contains("avg(amount)"));
        assert!(statements[3].contains("BETWEEN"));
    }

    #[test]
    fn builtin_kind_parsing_and_names() {
        assert_eq!(BuiltinKind::parse("tpcb"), Some(BuiltinKind::Tpcb));
        assert_eq!(BuiltinKind::parse("pgbench"), Some(BuiltinKind::Tpcb));
        assert_eq!(BuiltinKind::parse("oltp"), Some(BuiltinKind::Oltp));
        assert_eq!(BuiltinKind::parse("scan"), Some(BuiltinKind::Scan));
        assert_eq!(BuiltinKind::parse("nope"), None);
        assert_eq!(BuiltinKind::Tpcb.to_string(), "tpcb");
    }

    #[test]
    fn builtin_dispatches() {
        let mut builtin = Builtin::new(BuiltinKind::Tpcb, 1, 3);
        assert!(!builtin.setup_sql().is_empty());
        assert!(builtin.next_transaction().contains("pgbench_accounts"));

        let mut oltp = Builtin::new(BuiltinKind::Oltp, 1, 3);
        assert!(!oltp.setup_sql().is_empty());
        assert!(oltp.next_transaction().contains("oltp_kv"));

        let mut scan = Builtin::new(BuiltinKind::Scan, 1, 3);
        assert!(!scan.setup_sql().is_empty());
        assert!(scan.next_transaction().starts_with("SELECT"));
    }
}
