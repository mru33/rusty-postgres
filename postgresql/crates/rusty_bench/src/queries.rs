//! Embedded analytical query sets.
//!
//! [`TpchQueries`] holds the 22 TPC-H query templates and [`ClickBenchQueries`]
//! holds 43 analytical queries over the ClickBench `hits` schema. Both are
//! plain SQL text: the caller supplies a connection through
//! [`crate::query_runner`].

use crate::BenchError;

/// Placeholder names understood by [`TpchQueries::substitute`].
pub const TPCH_PLACEHOLDERS: [&str; 8] = [
    "date", "delta", "brand", "region", "nation", "type", "segment", "fraction",
];

/// Values substituted into the TPC-H templates.
#[derive(Clone, Debug, PartialEq)]
pub struct TpchParams {
    /// A date literal body, such as `1995-01-01` (templates add the quotes).
    pub date: String,
    /// A small integer delta used by the discount range.
    pub delta: i64,
    /// Part brand, such as `Brand#23`.
    pub brand: String,
    /// Region name, such as `EUROPE`.
    pub region: String,
    /// Nation name, such as `GERMANY`.
    pub nation: String,
    /// Part type fragment.
    pub type_name: String,
    /// Market segment, such as `BUILDING`.
    pub segment: String,
    /// Fraction used by the revenue-share queries.
    pub fraction: f64,
}

impl Default for TpchParams {
    fn default() -> Self {
        Self {
            date: "1995-01-01".to_owned(),
            delta: 1,
            brand: "Brand#23".to_owned(),
            region: "EUROPE".to_owned(),
            nation: "GERMANY".to_owned(),
            type_name: "ECONOMY ANODIZED STEEL".to_owned(),
            segment: "BUILDING".to_owned(),
            fraction: 0.06,
        }
    }
}

impl TpchParams {
    /// `(name, rendered value)` pairs for substitution.
    pub fn values(&self) -> Vec<(&'static str, String)> {
        vec![
            ("date", self.date.clone()),
            ("delta", self.delta.to_string()),
            ("brand", self.brand.clone()),
            ("region", self.region.clone()),
            ("nation", self.nation.clone()),
            ("type", self.type_name.clone()),
            ("segment", self.segment.clone()),
            ("fraction", crate::report::format_fixed(self.fraction, 2)),
        ]
    }
}

/// The 22 TPC-H query templates.
///
/// Indices are zero-based: index 0 is query 1 and index 21 is query 22.
pub struct TpchQueries;

impl TpchQueries {
    /// Number of queries.
    pub const COUNT: usize = 22;

    /// Every template, in TPC-H query order.
    pub fn all() -> &'static [&'static str] {
        &TPCH_QUERIES
    }

    /// The template at zero-based `index`.
    pub fn query(index: usize) -> Option<&'static str> {
        TPCH_QUERIES.get(index).copied()
    }

    /// Substitutes `params` into the template at zero-based `index`.
    ///
    /// The returned SQL contains no `{{placeholder}}` text.
    pub fn substitute(index: usize, params: &TpchParams) -> Result<String, BenchError> {
        let template = Self::query(index).ok_or_else(|| {
            BenchError::Config(format!(
                "TPC-H query index {index} is out of range 0..{}",
                Self::COUNT
            ))
        })?;
        let mut sql = template.to_owned();
        for (name, value) in params.values() {
            sql = sql.replace(&format!("{{{{{name}}}}}"), &value);
        }
        if let Some(placeholder) = first_unresolved_placeholder(&sql) {
            return Err(BenchError::Parse(format!(
                "unresolved placeholder {placeholder} in TPC-H query {}",
                index + 1
            )));
        }
        Ok(sql)
    }
}

/// The 43 ClickBench queries over the hits schema.
pub struct ClickBenchQueries;

impl ClickBenchQueries {
    /// Number of queries.
    pub const COUNT: usize = 43;

    /// Every query, in order.
    pub fn all() -> &'static [&'static str] {
        &CLICKBENCH_QUERIES
    }

    /// The query at zero-based `index`.
    pub fn get(index: usize) -> Option<&'static str> {
        CLICKBENCH_QUERIES.get(index).copied()
    }

    /// Number of embedded queries.
    pub fn len() -> usize {
        CLICKBENCH_QUERIES.len()
    }
}

/// The first `{{name}}` placeholder still present in `sql`.
pub fn first_unresolved_placeholder(sql: &str) -> Option<String> {
    let start = sql.find("{{")?;
    let rest = &sql[start + 2..];
    let end = rest.find("}}")?;
    Some(format!("{{{{{}}}}}", &rest[..end]))
}

/// A summary of structural template validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationReport {
    /// TPC-H templates checked.
    pub tpch: usize,
    /// ClickBench queries checked.
    pub clickbench: usize,
    /// Problems found.
    pub errors: Vec<String>,
}

impl ValidationReport {
    /// Whether no problems were found.
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Checks query counts, placeholder names and substitution.
///
/// This does not invoke a SQL parser; the parser check lives in
/// [`validate_with`].
pub fn validate_structural() -> ValidationReport {
    let mut errors = Vec::new();
    if TpchQueries::all().len() != TpchQueries::COUNT {
        errors.push("TPC-H query count does not match".to_owned());
    }
    if ClickBenchQueries::all().len() != ClickBenchQueries::COUNT {
        errors.push("ClickBench query count does not match".to_owned());
    }

    let params = TpchParams::default();
    for (index, template) in TpchQueries::all().iter().enumerate() {
        for placeholder in placeholders(template) {
            if !TPCH_PLACEHOLDERS.contains(&placeholder.as_str()) {
                errors.push(format!(
                    "TPC-H query {} uses unknown placeholder {placeholder}",
                    index + 1
                ));
            }
        }
        match TpchQueries::substitute(index, &params) {
            Ok(sql) => {
                if let Some(placeholder) = first_unresolved_placeholder(&sql) {
                    errors.push(format!(
                        "TPC-H query {} leaves {placeholder} unresolved",
                        index + 1
                    ));
                }
            }
            Err(error) => errors.push(format!("TPC-H query {}: {error}", index + 1)),
        }
    }
    for (index, query) in ClickBenchQueries::all().iter().enumerate() {
        if query.trim().is_empty() {
            errors.push(format!("ClickBench query {index} is empty"));
        }
    }

    ValidationReport {
        tpch: TpchQueries::all().len(),
        clickbench: ClickBenchQueries::all().len(),
        errors,
    }
}

/// Runs [`validate_structural`] and parses every template with `parser`.
pub fn validate_with<P>(mut parser: P) -> ValidationReport
where
    P: FnMut(&str) -> Result<(), String>,
{
    let mut report = validate_structural();
    let params = TpchParams::default();
    for (index, _) in TpchQueries::all().iter().enumerate() {
        match TpchQueries::substitute(index, &params) {
            Ok(sql) => {
                if let Err(error) = parser(&sql) {
                    report
                        .errors
                        .push(format!("TPC-H query {} does not parse: {error}", index + 1));
                }
            }
            Err(error) => report
                .errors
                .push(format!("TPC-H query {}: {error}", index + 1)),
        }
    }
    for (index, query) in ClickBenchQueries::all().iter().enumerate() {
        if let Err(error) = parser(query) {
            report
                .errors
                .push(format!("ClickBench query {index} does not parse: {error}"));
        }
    }
    report
}

/// Validates every template with the `rusty_sql` parser.
pub fn validate_with_rusty_sql() -> ValidationReport {
    validate_with(|sql| {
        rusty_sql::parse_sql(sql)
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
}

fn placeholders(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        names.push(after[..end].to_owned());
        rest = &after[end + 2..];
    }
    names
}

const TPCH_QUERIES: [&str; 22] = [
    // Q1
    "SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qty, \
     sum(l_extendedprice) AS sum_base_price, \
     sum(l_extendedprice * (1 - l_discount)) AS sum_disc_price, \
     sum(l_extendedprice * (1 - l_discount) * (1 + l_tax)) AS sum_charge, \
     avg(l_quantity) AS avg_qty, avg(l_extendedprice) AS avg_price, \
     avg(l_discount) AS avg_disc, count(*) AS count_order \
     FROM lineitem WHERE l_shipdate <= '{{date}}' \
     GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus",
    // Q2
    "SELECT s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_address, s_phone, s_comment \
     FROM part, supplier, partsupp, nation, region \
     WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey AND p_brand = '{{brand}}' \
       AND p_type LIKE '%{{type}}' AND s_nationkey = n_nationkey \
       AND n_regionkey = r_regionkey AND r_name = '{{region}}' \
       AND ps_supplycost = (SELECT min(ps_supplycost) FROM partsupp, supplier, nation, region \
         WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey \
           AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey \
           AND r_name = '{{region}}') \
     ORDER BY s_acctbal DESC, n_name, s_name, p_partkey LIMIT 100",
    // Q3
    "SELECT l_orderkey, sum(l_extendedprice * (1 - l_discount)) AS revenue, \
     o_orderdate, o_shippriority \
     FROM customer, orders, lineitem \
     WHERE c_mktsegment = '{{segment}}' AND c_custkey = o_custkey \
       AND l_orderkey = o_orderkey AND o_orderdate < '{{date}}' \
       AND l_shipdate > '{{date}}' \
     GROUP BY l_orderkey, o_orderdate, o_shippriority \
     ORDER BY revenue DESC, o_orderdate LIMIT 10",
    // Q4
    "SELECT o_orderpriority, count(*) AS order_count FROM orders \
     WHERE o_orderdate >= '{{date}}' AND o_orderdate < '1993-10-01' \
       AND EXISTS (SELECT * FROM lineitem WHERE l_orderkey = o_orderkey \
         AND l_commitdate < l_receiptdate) \
     GROUP BY o_orderpriority ORDER BY o_orderpriority",
    // Q5
    "SELECT n_name, sum(l_extendedprice * (1 - l_discount)) AS revenue \
     FROM customer, orders, lineitem, supplier, nation, region \
     WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey \
       AND l_suppkey = s_suppkey AND c_nationkey = s_nationkey \
       AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey \
       AND r_name = '{{region}}' AND o_orderdate >= '{{date}}' \
       AND o_orderdate < '1995-01-01' \
     GROUP BY n_name ORDER BY revenue DESC",
    // Q6
    "SELECT sum(l_extendedprice * l_discount) AS revenue FROM lineitem \
     WHERE l_shipdate >= '{{date}}' AND l_shipdate < '1995-01-01' \
       AND l_discount BETWEEN {{fraction}} - {{delta}} AND {{fraction}} + {{delta}} \
       AND l_quantity < 24",
    // Q7
    "SELECT supp_nation, cust_nation, l_year, sum(volume) AS revenue FROM \
     (SELECT n1.n_name AS supp_nation, n2.n_name AS cust_nation, \
        date_part('year', l_shipdate) AS l_year, \
        l_extendedprice * (1 - l_discount) AS volume \
      FROM supplier, lineitem, orders, customer, nation n1, nation n2 \
      WHERE s_suppkey = l_suppkey AND o_orderkey = l_orderkey \
        AND c_custkey = o_custkey AND s_nationkey = n1.n_nationkey \
        AND c_nationkey = n2.n_nationkey \
        AND ((n1.n_name = '{{nation}}' AND n2.n_name = 'GERMANY') \
          OR (n1.n_name = 'GERMANY' AND n2.n_name = '{{nation}}')) \
        AND l_shipdate BETWEEN '{{date}}' AND '1996-12-31') AS shipping \
     GROUP BY supp_nation, cust_nation, l_year \
     ORDER BY supp_nation, cust_nation, l_year",
    // Q8
    "SELECT o_year, sum(CASE WHEN nation = '{{nation}}' THEN volume ELSE 0 END) \
       / sum(volume) AS mkt_share FROM \
     (SELECT date_part('year', o_orderdate) AS o_year, \
        l_extendedprice * (1 - l_discount) AS volume, n2.n_name AS nation \
      FROM part, supplier, lineitem, orders, customer, nation n1, nation n2, region \
      WHERE p_partkey = l_partkey AND s_suppkey = l_suppkey \
        AND l_orderkey = o_orderkey AND o_custkey = c_custkey \
        AND c_nationkey = n1.n_nationkey AND n1.n_regionkey = r_regionkey \
        AND r_name = '{{region}}' AND s_nationkey = n2.n_nationkey \
        AND o_orderdate BETWEEN '{{date}}' AND '1996-12-31' \
        AND p_type = '{{type}}') AS all_nations \
     GROUP BY o_year ORDER BY o_year",
    // Q9
    "SELECT nation, o_year, sum(amount) AS sum_profit FROM \
     (SELECT n_name AS nation, date_part('year', o_orderdate) AS o_year, \
        l_extendedprice * (1 - l_discount) - ps_supplycost * l_quantity AS amount \
      FROM part, supplier, lineitem, partsupp, orders, nation \
      WHERE s_suppkey = l_suppkey AND ps_suppkey = l_suppkey \
        AND ps_partkey = l_partkey AND p_partkey = l_partkey \
        AND o_orderkey = l_orderkey AND s_nationkey = n_nationkey \
        AND p_name LIKE '%{{type}}%') AS profit \
     GROUP BY nation, o_year ORDER BY nation, o_year DESC",
    // Q10
    "SELECT c_custkey, c_name, sum(l_extendedprice * (1 - l_discount)) AS revenue, \
     c_acctbal, n_name, c_address, c_phone, c_comment \
     FROM customer, orders, lineitem, nation \
     WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey \
       AND o_orderdate >= '{{date}}' AND o_orderdate < '1994-01-01' \
       AND l_returnflag = 'R' AND c_nationkey = n_nationkey \
     GROUP BY c_custkey, c_name, c_acctbal, c_phone, n_name, c_address, c_comment \
     ORDER BY revenue DESC LIMIT 20",
    // Q11
    "SELECT ps_partkey, sum(ps_supplycost * ps_availqty) AS value \
     FROM partsupp, supplier, nation \
     WHERE ps_suppkey = s_suppkey AND s_nationkey = n_nationkey \
       AND n_name = '{{nation}}' GROUP BY ps_partkey \
     HAVING sum(ps_supplycost * ps_availqty) > \
       (SELECT sum(ps_supplycost * ps_availqty) * {{fraction}} \
        FROM partsupp, supplier, nation \
        WHERE ps_suppkey = s_suppkey AND s_nationkey = n_nationkey \
          AND n_name = '{{nation}}') \
     ORDER BY value DESC",
    // Q12
    "SELECT l_shipmode, \
       sum(CASE WHEN o_orderpriority = '1-URGENT' OR o_orderpriority = '2-HIGH' \
         THEN 1 ELSE 0 END) AS high_line_count, \
       sum(CASE WHEN o_orderpriority <> '1-URGENT' AND o_orderpriority <> '2-HIGH' \
         THEN 1 ELSE 0 END) AS low_line_count \
     FROM orders, lineitem \
     WHERE o_orderkey = l_orderkey AND l_shipmode IN ('MAIL', 'SHIP') \
       AND l_commitdate < l_receiptdate AND l_shipdate < l_commitdate \
       AND l_receiptdate >= '{{date}}' AND l_receiptdate < '1995-01-01' \
     GROUP BY l_shipmode ORDER BY l_shipmode",
    // Q13
    "SELECT c_count, count(*) AS custdist FROM \
     (SELECT c_custkey, count(o_orderkey) AS c_count \
      FROM customer LEFT OUTER JOIN orders ON c_custkey = o_custkey \
        AND o_comment NOT LIKE '%{{segment}}%' \
      GROUP BY c_custkey) AS c_orders \
     GROUP BY c_count ORDER BY custdist DESC, c_count DESC",
    // Q14
    "SELECT 100.00 * sum(CASE WHEN p_type LIKE 'PROMO%' \
       THEN l_extendedprice * (1 - l_discount) ELSE 0 END) \
       / sum(l_extendedprice * (1 - l_discount)) AS promo_revenue \
     FROM lineitem, part \
     WHERE l_partkey = p_partkey AND l_shipdate >= '{{date}}' \
       AND l_shipdate < '1996-01-01'",
    // Q15
    "SELECT s_suppkey, s_name, s_address, s_phone, total_revenue \
     FROM supplier, (SELECT l_suppkey AS supplier_no, \
        sum(l_extendedprice * (1 - l_discount)) AS total_revenue \
        FROM lineitem WHERE l_shipdate >= '{{date}}' AND l_shipdate < '1997-01-01' \
        GROUP BY l_suppkey) AS revenue \
     WHERE s_suppkey = supplier_no AND total_revenue = \
       (SELECT max(total_revenue) FROM \
         (SELECT l_suppkey, sum(l_extendedprice * (1 - l_discount)) AS total_revenue \
          FROM lineitem WHERE l_shipdate >= '{{date}}' AND l_shipdate < '1997-01-01' \
          GROUP BY l_suppkey) AS max_revenue) \
     ORDER BY s_suppkey",
    // Q16
    "SELECT p_brand, p_type, p_size, count(DISTINCT ps_suppkey) AS supplier_cnt \
     FROM partsupp, part \
     WHERE p_partkey = ps_partkey AND p_brand <> '{{brand}}' \
       AND p_type NOT LIKE '{{type}}%' AND p_size IN (1, 2, 3, 4, 5, 6, 7, 8) \
       AND ps_suppkey NOT IN \
         (SELECT s_suppkey FROM supplier WHERE s_comment LIKE '%Customer%Complaints%') \
     GROUP BY p_brand, p_type, p_size \
     ORDER BY supplier_cnt DESC, p_brand, p_type, p_size",
    // Q17
    "SELECT sum(l_extendedprice) / 7.0 AS avg_yearly FROM lineitem, part \
     WHERE p_partkey = l_partkey AND p_brand = '{{brand}}' \
       AND p_container = 'MED BOX' \
       AND l_quantity < (SELECT 0.2 * avg(l_quantity) FROM lineitem \
         WHERE l_partkey = p_partkey)",
    // Q18
    "SELECT c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice, sum(l_quantity) \
     FROM customer, orders, lineitem \
     WHERE o_orderkey IN (SELECT l_orderkey FROM lineitem \
         GROUP BY l_orderkey HAVING sum(l_quantity) > 300) \
       AND c_custkey = o_custkey AND o_orderkey = l_orderkey \
     GROUP BY c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice \
     ORDER BY o_totalprice DESC, o_orderdate LIMIT 100",
    // Q19
    "SELECT sum(l_extendedprice * (1 - l_discount)) AS revenue FROM lineitem, part \
     WHERE (p_partkey = l_partkey AND p_brand = '{{brand}}' \
         AND p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG') \
         AND l_quantity >= 1 AND l_quantity <= 1 + 10 AND p_size BETWEEN 1 AND 5 \
         AND l_shipmode IN ('AIR', 'AIR REG') AND l_shipinstruct = 'DELIVER IN PERSON') \
       OR (p_partkey = l_partkey AND p_brand = '{{brand}}' \
         AND p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK') \
         AND l_quantity >= 10 AND l_quantity <= 10 + 10 AND p_size BETWEEN 1 AND 10 \
         AND l_shipmode IN ('AIR', 'AIR REG') AND l_shipinstruct = 'DELIVER IN PERSON') \
       OR (p_partkey = l_partkey AND p_brand = '{{brand}}' \
         AND p_container IN ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG') \
         AND l_quantity >= 20 AND l_quantity <= 20 + 10 AND p_size BETWEEN 1 AND 15 \
         AND l_shipmode IN ('AIR', 'AIR REG') AND l_shipinstruct = 'DELIVER IN PERSON')",
    // Q20
    "SELECT s_name, s_address FROM supplier, nation \
     WHERE s_suppkey IN \
       (SELECT ps_suppkey FROM partsupp \
        WHERE ps_partkey IN (SELECT p_partkey FROM part WHERE p_name LIKE '{{type}}%') \
          AND ps_availqty > (SELECT 0.5 * sum(l_quantity) FROM lineitem \
            WHERE l_partkey = ps_partkey AND l_suppkey = ps_suppkey \
              AND l_shipdate >= '{{date}}' AND l_shipdate < '1995-01-01')) \
       AND s_nationkey = n_nationkey AND n_name = '{{nation}}' \
     ORDER BY s_name",
    // Q21
    "SELECT s_name, count(*) AS numwait \
     FROM supplier, lineitem l1, orders, nation \
     WHERE s_suppkey = l1.l_suppkey AND o_orderkey = l1.l_orderkey \
       AND o_orderstatus = 'F' AND l1.l_receiptdate > l1.l_commitdate \
       AND EXISTS (SELECT * FROM lineitem l2 \
         WHERE l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <> l1.l_suppkey) \
       AND NOT EXISTS (SELECT * FROM lineitem l3 \
         WHERE l3.l_orderkey = l1.l_orderkey AND l3.l_suppkey <> l1.l_suppkey \
           AND l3.l_receiptdate > l3.l_commitdate) \
       AND s_nationkey = n_nationkey AND n_name = '{{nation}}' \
     GROUP BY s_name ORDER BY numwait DESC, s_name LIMIT 100",
    // Q22
    "SELECT cntrycode, count(*) AS numcust, sum(c_acctbal) AS totacctbal FROM \
     (SELECT substr(c_phone, 1, 2) AS cntrycode, c_acctbal FROM customer \
      WHERE substr(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17') \
        AND c_acctbal > (SELECT avg(c_acctbal) FROM customer \
          WHERE c_acctbal > 0.00 \
            AND substr(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17'))) \
       AS custsale \
     GROUP BY cntrycode ORDER BY cntrycode",
];

const CLICKBENCH_QUERIES: [&str; 43] = [
    "SELECT count(*) FROM hits",
    "SELECT count(*) FROM hits WHERE GoodEvent = 1",
    "SELECT count(*) FROM hits WHERE IsRefresh = 0",
    "SELECT count(*) FROM hits WHERE IsMobile = 1",
    "SELECT avg(ResolutionWidth) FROM hits",
    "SELECT avg(ResolutionHeight) FROM hits",
    "SELECT min(EventTime), max(EventTime) FROM hits",
    "SELECT count(DISTINCT UserID) FROM hits",
    "SELECT count(DISTINCT CounterID) FROM hits",
    "SELECT count(DISTINCT URLHash) FROM hits",
    "SELECT CounterID, count(*) AS c FROM hits GROUP BY CounterID ORDER BY c DESC LIMIT 10",
    "SELECT RegionID, count(*) AS c FROM hits GROUP BY RegionID ORDER BY c DESC LIMIT 10",
    "SELECT RefererCategoryID, count(*) AS c FROM hits GROUP BY RefererCategoryID ORDER BY c DESC LIMIT 10",
    "SELECT URLCategoryID, count(*) AS c FROM hits GROUP BY URLCategoryID ORDER BY c DESC LIMIT 10",
    "SELECT avg(ParamPrice) FROM hits",
    "SELECT sum(ParamPrice) FROM hits",
    "SELECT count(*) FROM hits WHERE ParamPrice > 1000",
    "SELECT JavaEnable, count(*) FROM hits GROUP BY JavaEnable ORDER BY JavaEnable",
    "SELECT IsMobile, avg(ResolutionWidth) FROM hits GROUP BY IsMobile ORDER BY IsMobile",
    "SELECT EventDate, count(*) AS c FROM hits GROUP BY EventDate ORDER BY EventDate LIMIT 10",
    "SELECT count(*) FROM hits WHERE SearchPhrase <> ''",
    "SELECT SearchPhrase, count(*) AS c FROM hits WHERE SearchPhrase <> '' GROUP BY SearchPhrase ORDER BY c DESC LIMIT 10",
    "SELECT count(*) FROM hits WHERE URLHash = RefererHash",
    "SELECT count(*) FROM hits WHERE URLHash <> RefererHash",
    "SELECT URL, count(*) AS c FROM hits GROUP BY URL ORDER BY c DESC LIMIT 10",
    "SELECT Referer, count(*) AS c FROM hits GROUP BY Referer ORDER BY c DESC LIMIT 10",
    "SELECT max(WatchID), min(WatchID) FROM hits",
    "SELECT sum(ResolutionWidth * ResolutionHeight) FROM hits",
    "SELECT ResolutionWidth, count(*) AS c FROM hits GROUP BY ResolutionWidth ORDER BY c DESC LIMIT 10",
    "SELECT count(*) FROM hits WHERE ResolutionWidth >= 1920",
    "SELECT count(*) FROM hits WHERE ResolutionHeight >= 1080",
    "SELECT GoodEvent, avg(ParamPrice) FROM hits GROUP BY GoodEvent ORDER BY GoodEvent",
    "SELECT count(*) FROM hits WHERE EventTime >= 1600000000 AND EventTime < 1630000000",
    "SELECT count(*) FROM hits WHERE EventDate > 10000",
    "SELECT CounterID, count(*) AS c FROM hits GROUP BY CounterID HAVING count(*) > 10 ORDER BY c DESC LIMIT 5",
    "SELECT UserID, sum(ParamPrice) AS total FROM hits GROUP BY UserID ORDER BY total DESC LIMIT 10",
    "SELECT RegionID, avg(ParamPrice) FROM hits GROUP BY RegionID ORDER BY RegionID LIMIT 10",
    "SELECT count(*) FROM hits WHERE Title LIKE '%title%'",
    "SELECT count(*) FROM hits WHERE URL LIKE 'https://example.com/%'",
    "SELECT min(EventTime), max(EventTime), avg(EventTime) FROM hits",
    "SELECT EventDate, sum(ResolutionWidth) FROM hits GROUP BY EventDate ORDER BY EventDate DESC LIMIT 5",
    "SELECT count(*) FROM hits WHERE IsRefresh = 1 AND IsMobile = 0",
    "SELECT avg(ResolutionWidth), avg(ResolutionHeight), avg(ParamPrice) FROM hits WHERE GoodEvent = 1",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_counts_are_stable() {
        assert_eq!(TpchQueries::all().len(), 22);
        assert_eq!(TpchQueries::COUNT, 22);
        assert_eq!(ClickBenchQueries::all().len(), 43);
        assert_eq!(ClickBenchQueries::len(), 43);
        assert!(TpchQueries::query(21).is_some());
        assert!(TpchQueries::query(22).is_none());
        assert!(ClickBenchQueries::get(42).is_some());
        assert!(ClickBenchQueries::get(43).is_none());
    }

    #[test]
    fn every_tpch_template_substitutes_every_parameter() {
        let params = TpchParams::default();
        for (index, template) in TpchQueries::all().iter().enumerate() {
            let sql = TpchQueries::substitute(index, &params).unwrap();
            assert_eq!(
                first_unresolved_placeholder(&sql),
                None,
                "query {}",
                index + 1
            );
            for placeholder in placeholders(template) {
                assert!(
                    TPCH_PLACEHOLDERS.contains(&placeholder.as_str()),
                    "unknown {placeholder}"
                );
            }
        }
    }

    #[test]
    fn every_parameter_appears_in_some_template() {
        let joined = TpchQueries::all().join("\n");
        for name in TPCH_PLACEHOLDERS {
            assert!(joined.contains(&format!("{{{{{name}}}}}")), "{name}");
        }
    }

    #[test]
    fn substitution_uses_the_given_values() {
        let params = TpchParams {
            date: "2001-02-03".to_owned(),
            delta: 2,
            brand: "Brand#99".to_owned(),
            region: "ASIA".to_owned(),
            nation: "JAPAN".to_owned(),
            type_name: "STANDARD BRUSHED".to_owned(),
            segment: "MACHINERY".to_owned(),
            fraction: 0.25,
        };
        let q1 = TpchQueries::substitute(0, &params).unwrap();
        assert!(q1.contains("'2001-02-03'"));
        let q2 = TpchQueries::substitute(1, &params).unwrap();
        assert!(q2.contains("'Brand#99'"));
        assert!(q2.contains("'ASIA'"));
        let q6 = TpchQueries::substitute(5, &params).unwrap();
        assert!(q6.contains("0.25 - 2"));
        assert!(q6.contains("0.25 + 2"));
        let q13 = TpchQueries::substitute(12, &params).unwrap();
        assert!(q13.contains("MACHINERY"));
        let q21 = TpchQueries::substitute(20, &params).unwrap();
        assert!(q21.contains("'JAPAN'"));
    }

    #[test]
    fn substitute_rejects_out_of_range_index() {
        assert!(matches!(
            TpchQueries::substitute(22, &TpchParams::default()),
            Err(BenchError::Config(_))
        ));
    }

    #[test]
    fn clickbench_queries_reference_hits_columns() {
        for query in ClickBenchQueries::all() {
            assert!(query.contains("hits"), "{query}");
            assert!(!query.trim().is_empty());
        }
        assert!(ClickBenchQueries::all()[0].contains("count(*)"));
    }

    #[test]
    fn structural_validation_passes() {
        let report = validate_structural();
        assert!(report.is_valid(), "{:?}", report.errors);
        assert_eq!(report.tpch, 22);
        assert_eq!(report.clickbench, 43);
    }

    #[test]
    fn templates_parse_with_rusty_sql() {
        let report = validate_with_rusty_sql();
        assert!(report.is_valid(), "{:#?}", report.errors);
    }

    #[test]
    fn validate_with_records_parser_errors() {
        let report = validate_with(|_| Err("nope".to_owned()));
        assert!(!report.is_valid());
        assert_eq!(report.errors.len(), 65);

        let report = validate_with(|sql| {
            if sql.trim().is_empty() {
                Err("empty".to_owned())
            } else {
                Ok(())
            }
        });
        assert!(report.is_valid(), "{:?}", report.errors);
    }
}
