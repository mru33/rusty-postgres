//! Deterministic benchmark data generators.
//!
//! These generators are for benchmarking only. The TPC-H and SSB output
//! follows the published schemas and cardinalities, but it is not an official
//! TPC-H or SSB compliant run: the values are synthetic and the reference
//! query validation and audit requirements of those benchmarks are not
//! implemented.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::BenchError;
use crate::analytical::tpch_schema_sql;
use crate::report::{Json, render_table};
use crate::workload::Rng;

/// Validates a scale factor.
fn validate_scale(scale: f64) -> Result<(), BenchError> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(BenchError::Config(
            "scale factor must be a positive finite number".to_owned(),
        ));
    }
    Ok(())
}

/// Scales a base cardinality, keeping at least one row.
fn scaled(base: u64, scale: f64) -> u64 {
    ((base as f64 * scale).round() as u64).max(1)
}

fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.unsigned_abs();
    format!("{sign}{}.{:02}", cents / 100, cents % 100)
}

/// Converts days since 1970-01-01 into `YYYY-MM-DD`.
fn format_date(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days since the epoch for 1992-01-01, the TPC-H data start.
const TPCH_START_DAYS: i64 = 8_035;

fn write_row<W: Write>(writer: &mut W, fields: &[String]) -> Result<(), BenchError> {
    for field in fields {
        write!(writer, "{field}|")?;
    }
    writeln!(writer)?;
    Ok(())
}

fn write_schema(directory: &Path, statements: &[String]) -> Result<(), BenchError> {
    let mut text = statements.join(";\n");
    text.push_str(";\n");
    std::fs::write(directory.join("schema.sql"), text)?;
    Ok(())
}

/// Row counts produced by the TPC-H generator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TpchCounts {
    /// `region` rows.
    pub region: u64,
    /// `nation` rows.
    pub nation: u64,
    /// `part` rows.
    pub part: u64,
    /// `supplier` rows.
    pub supplier: u64,
    /// `partsupp` rows.
    pub partsupp: u64,
    /// `customer` rows.
    pub customer: u64,
    /// `orders` rows.
    pub orders: u64,
    /// `lineitem` rows.
    pub lineitem: u64,
}

impl TpchCounts {
    /// The total row count across all tables.
    pub fn total(&self) -> u64 {
        self.region
            + self.nation
            + self.part
            + self.supplier
            + self.partsupp
            + self.customer
            + self.orders
            + self.lineitem
    }

    /// The counts as `(table, rows)` pairs in load order.
    pub fn rows(&self) -> Vec<(&'static str, u64)> {
        vec![
            ("region", self.region),
            ("nation", self.nation),
            ("customer", self.customer),
            ("supplier", self.supplier),
            ("part", self.part),
            ("partsupp", self.partsupp),
            ("orders", self.orders),
            ("lineitem", self.lineitem),
        ]
    }
}

/// The official TPC-H SF=1 cardinalities scaled by `scale`.
///
/// `region` and `nation` are fixed at 5 and 25; the other tables scale from
/// their SF=1 counts (lineitem from 6,001,215).
pub fn tpch_counts(scale: f64) -> Result<TpchCounts, BenchError> {
    validate_scale(scale)?;
    let orders = scaled(1_500_000, scale);
    Ok(TpchCounts {
        region: 5,
        nation: 25,
        part: scaled(200_000, scale),
        supplier: scaled(10_000, scale),
        partsupp: scaled(200_000, scale) * 4,
        customer: scaled(150_000, scale),
        orders,
        lineitem: scaled(6_001_215, scale).max(orders),
    })
}

/// Writes all eight TPC-H tables as pipe-delimited `.tbl` files plus
/// `schema.sql`.
pub fn generate_tpch(scale: f64, seed: u64, directory: &Path) -> Result<TpchCounts, BenchError> {
    let counts = tpch_counts(scale)?;
    std::fs::create_dir_all(directory)?;
    write_schema(directory, &tpch_schema_sql())?;

    let region_names = ["AFRICA", "AMERICA", "ASIA", "EUROPE", "MIDDLE EAST"];
    let nation_names = [
        "ALGERIA",
        "ARGENTINA",
        "BRAZIL",
        "CANADA",
        "EGYPT",
        "ETHIOPIA",
        "FRANCE",
        "GERMANY",
        "INDIA",
        "INDONESIA",
        "IRAN",
        "IRAQ",
        "JAPAN",
        "JORDAN",
        "KENYA",
        "MOROCCO",
        "MOZAMBIQUE",
        "PERU",
        "CHINA",
        "ROMANIA",
        "SAUDI ARABIA",
        "VIETNAM",
        "RUSSIA",
        "UNITED KINGDOM",
        "UNITED STATES",
    ];

    let mut rng = Rng::new(seed ^ 0x5450_4348);
    let mut writer = table_writer(directory, "region")?;
    for key in 0..counts.region {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                region_names[(key as usize) % region_names.len()].to_owned(),
                format!("region comment {key}"),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "nation")?;
    for key in 0..counts.nation {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                nation_names[(key as usize) % nation_names.len()].to_owned(),
                (key % counts.region).to_string(),
                format!("nation comment {key}"),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "supplier")?;
    for key in 1..=counts.supplier {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("Supplier#{key:09}"),
                format!("{} address {}", key % 97, key),
                (key % counts.nation).to_string(),
                format!(
                    "{:02}-{:03}-{:03}-{:04}",
                    key % 100,
                    key % 1000,
                    key % 1000,
                    key % 10000
                ),
                money(rng.range(0, 1_000_000) as i64 - 500_000),
                format!("supplier comment {key}"),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "part")?;
    for key in 1..=counts.part {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("part name {key}"),
                format!("Manufacturer#{}", key % 5 + 1),
                format!("Brand#{}", key % 25 + 1),
                format!("TYPE{}", key % 10),
                (key % 50 + 1).to_string(),
                format!("SM BOX {}", key % 10),
                money((key % 100_000) as i64 + 100),
                format!("part comment {key}"),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "partsupp")?;
    for part in 1..=counts.part {
        for slot in 0..4u64 {
            let supplier = supplier_for(part, slot, counts.supplier);
            write_row(
                &mut writer,
                &[
                    part.to_string(),
                    supplier.to_string(),
                    (rng.range(1, 9_999)).to_string(),
                    money(rng.range(100, 100_000) as i64),
                    format!("partsupp comment {part}/{supplier}"),
                ],
            )?;
        }
    }
    drop(writer);

    let mut writer = table_writer(directory, "customer")?;
    for key in 1..=counts.customer {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("Customer#{key:09}"),
                format!("{} customer address", key % 89),
                (key % counts.nation).to_string(),
                format!(
                    "{:02}-{:03}-{:03}-{:04}",
                    key % 100,
                    key % 1000,
                    key % 1000,
                    key % 10000
                ),
                money(rng.range(0, 1_000_000) as i64 - 500_000),
                [
                    "AUTOMOBILE",
                    "BUILDING",
                    "FURNITURE",
                    "MACHINERY",
                    "HOUSEHOLD",
                ][(key as usize) % 5]
                    .to_owned(),
                format!("customer comment {key}"),
            ],
        )?;
    }
    drop(writer);

    let orders_path = directory.join("orders.tbl");
    let lineitem_path = directory.join("lineitem.tbl");
    let mut orders = BufWriter::new(File::create(&orders_path)?);
    let mut lineitem = BufWriter::new(File::create(&lineitem_path)?);

    let base_lines = counts.lineitem / counts.orders;
    let extra_lines = counts.lineitem % counts.orders;
    for order in 1..=counts.orders {
        let customer = (order - 1) % counts.customer + 1;
        let orderdate = TPCH_START_DAYS + (order % 2_400) as i64;
        let lines = base_lines + u64::from(order <= extra_lines);
        let mut total = 0i64;
        for line in 1..=lines {
            let part = (order + line - 2) % counts.part + 1;
            let supplier = supplier_for(part, line % 4, counts.supplier);
            let quantity = (line % 50) + 1;
            let extended = (quantity as i64) * 100 + (part % 1_000) as i64;
            total += extended;
            let shipdate = orderdate + (line as i64 % 120);
            write_row(
                &mut lineitem,
                &[
                    order.to_string(),
                    part.to_string(),
                    supplier.to_string(),
                    line.to_string(),
                    quantity.to_string(),
                    money(extended),
                    money((line as i64) % 10),
                    money((line as i64) % 8),
                    if line % 3 == 0 { "R" } else { "N" }.to_owned(),
                    if line % 2 == 0 { "O" } else { "F" }.to_owned(),
                    format_date(shipdate),
                    format_date(shipdate - 2),
                    format_date(shipdate + 1),
                    "DELIVER IN PERSON".to_owned(),
                    ["AIR", "MAIL", "SHIP", "TRUCK"][(line as usize) % 4].to_owned(),
                    format!("lineitem comment {order}/{line}"),
                ],
            )?;
        }
        write_row(
            &mut orders,
            &[
                order.to_string(),
                customer.to_string(),
                ["O", "F", "P"][(order as usize) % 3].to_owned(),
                money(total),
                format_date(orderdate),
                ["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"]
                    [(order as usize) % 5]
                    .to_owned(),
                format!("Clerk#{}", order % 1000),
                "0".to_owned(),
                format!("order comment {order}"),
            ],
        )?;
    }
    orders.flush()?;
    lineitem.flush()?;

    Ok(counts)
}

fn supplier_for(part: u64, slot: u64, suppliers: u64) -> u64 {
    (part.wrapping_add(slot * 7) % suppliers) + 1
}

fn table_writer(directory: &Path, name: &str) -> Result<BufWriter<File>, BenchError> {
    Ok(BufWriter::new(File::create(
        directory.join(format!("{name}.tbl")),
    )?))
}

/// Row counts produced by the SSB generator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SsbCounts {
    /// `customer` rows.
    pub customer: u64,
    /// `supplier` rows.
    pub supplier: u64,
    /// `part` rows.
    pub part: u64,
    /// `date` rows (an alias of `dwdate`).
    pub date: u64,
    /// `dwdate` rows.
    pub dwdate: u64,
    /// `lineorder` rows.
    pub lineorder: u64,
}

impl SsbCounts {
    /// The total row count across all tables.
    pub fn total(&self) -> u64 {
        self.customer + self.supplier + self.part + self.date + self.dwdate + self.lineorder
    }

    /// The counts as `(table, rows)` pairs.
    pub fn rows(&self) -> Vec<(&'static str, u64)> {
        vec![
            ("customer", self.customer),
            ("supplier", self.supplier),
            ("part", self.part),
            ("date", self.date),
            ("dwdate", self.dwdate),
            ("lineorder", self.lineorder),
        ]
    }
}

/// SSB cardinalities for `scale` (SF=1: 300k customers, 2k suppliers,
/// 200k parts, 2557 dates and 6M lineorder rows).
pub fn ssb_counts(scale: f64) -> Result<SsbCounts, BenchError> {
    validate_scale(scale)?;
    let dates = 2_557;
    Ok(SsbCounts {
        customer: scaled(300_000, scale),
        supplier: scaled(2_000, scale),
        part: scaled(200_000, scale),
        date: dates,
        dwdate: dates,
        lineorder: scaled(6_000_000, scale),
    })
}

/// The SSB schema.
pub fn ssb_schema_sql() -> Vec<String> {
    vec![
        "DROP TABLE IF EXISTS lineorder".to_owned(),
        "DROP TABLE IF EXISTS dwdate".to_owned(),
        "DROP TABLE IF EXISTS date".to_owned(),
        "DROP TABLE IF EXISTS part".to_owned(),
        "DROP TABLE IF EXISTS supplier".to_owned(),
        "DROP TABLE IF EXISTS customer".to_owned(),
        "CREATE TABLE customer (c_custkey integer, c_name varchar(25), \
         c_address varchar(25), c_city varchar(10), c_nation varchar(15), \
         c_region varchar(12), c_phone varchar(15), c_mktsegment varchar(10))"
            .to_owned(),
        "CREATE TABLE supplier (s_suppkey integer, s_name varchar(25), \
         s_address varchar(25), s_city varchar(10), s_nation varchar(15), \
         s_region varchar(12), s_phone varchar(15))"
            .to_owned(),
        "CREATE TABLE part (p_partkey integer, p_name varchar(22), \
         p_mfgr varchar(6), p_category varchar(7), p_brand1 varchar(9), \
         p_color varchar(11), p_type varchar(25), p_size integer, \
         p_container varchar(10))"
            .to_owned(),
        "CREATE TABLE dwdate (d_datekey integer, d_date varchar(18), \
         d_dayofweek varchar(9), d_month varchar(9), d_year integer, \
         d_yearmonthnum integer, d_yearmonth varchar(7), d_daynuminweek integer, \
         d_daynuminmonth integer, d_daynuminyear integer, d_monthnuminyear integer, \
         d_weeknuminyear integer, d_sellingseason varchar(12), \
         d_lastdayinweekfl integer, d_lastdayinmonthfl integer, \
         d_holidayfl integer, d_weekdayfl integer)"
            .to_owned(),
        "CREATE TABLE date (LIKE dwdate)".to_owned(),
        "CREATE TABLE lineorder (lo_orderkey integer, lo_linenumber integer, \
         lo_custkey integer, lo_partkey integer, lo_suppkey integer, \
         lo_orderdate integer, lo_orderpriority varchar(15), \
         lo_shippriority integer, lo_quantity integer, lo_extendedprice integer, \
         lo_ordtotalprice integer, lo_discount integer, lo_revenue integer, \
         lo_supplycost integer, lo_tax integer, lo_commitdate integer, \
         lo_shipmode varchar(10))"
            .to_owned(),
    ]
}

/// Writes the SSB tables as pipe-delimited `.tbl` files plus `schema.sql`.
pub fn generate_ssb(scale: f64, seed: u64, directory: &Path) -> Result<SsbCounts, BenchError> {
    let counts = ssb_counts(scale)?;
    std::fs::create_dir_all(directory)?;
    write_schema(directory, &ssb_schema_sql())?;
    let regions = ["AMERICA", "ASIA", "EUROPE", "MIDDLE EAST", "AFRICA"];
    let nations = ["UNITED STATES", "CHINA", "GERMANY", "IRAQ", "EGYPT"];
    let mut rng = Rng::new(seed ^ 0x0053_5342);

    let mut writer = table_writer(directory, "customer")?;
    for key in 1..=counts.customer {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("Customer#{key}"),
                format!("address {key}"),
                format!("city {}", key % 100),
                nations[(key as usize) % nations.len()].to_owned(),
                regions[(key as usize) % regions.len()].to_owned(),
                format!(
                    "{:02}-{:03}-{:03}-{:04}",
                    key % 100,
                    key % 1000,
                    key % 1000,
                    key % 10000
                ),
                [
                    "AUTOMOBILE",
                    "BUILDING",
                    "FURNITURE",
                    "MACHINERY",
                    "HOUSEHOLD",
                ][(key as usize) % 5]
                    .to_owned(),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "supplier")?;
    for key in 1..=counts.supplier {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("Supplier#{key}"),
                format!("address {key}"),
                format!("city {}", key % 100),
                nations[(key as usize) % nations.len()].to_owned(),
                regions[(key as usize) % regions.len()].to_owned(),
                format!(
                    "{:02}-{:03}-{:03}-{:04}",
                    key % 100,
                    key % 1000,
                    key % 1000,
                    key % 10000
                ),
            ],
        )?;
    }
    drop(writer);

    let mut writer = table_writer(directory, "part")?;
    for key in 1..=counts.part {
        write_row(
            &mut writer,
            &[
                key.to_string(),
                format!("part {key}"),
                format!("MFGR#{}", key % 5 + 1),
                format!("MFGR#{}", key % 5 + 1),
                format!("MFGR#{}", key % 25 + 1),
                format!("color {key}"),
                format!("type {key}"),
                (key % 50 + 1).to_string(),
                format!("container {key}"),
            ],
        )?;
    }
    drop(writer);

    let mut date_writer = table_writer(directory, "date")?;
    let mut dwdate_writer = table_writer(directory, "dwdate")?;
    for day in 0..counts.dwdate {
        let days = day as i64;
        let date = format_date(TPCH_START_DAYS + days);
        let fields = vec![
            (day + 1).to_string(),
            date,
            [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday",
            ][(day as usize) % 7]
                .to_owned(),
            (day % 12 + 1).to_string(),
            (1992 + day / 365).to_string(),
            (1992 * 100 + day % 12 + 1).to_string(),
            format!("{}-{:02}", 1992 + day / 365, day % 12 + 1),
            (day % 7).to_string(),
            (day % 28).to_string(),
            (day % 365).to_string(),
            (day % 12 + 1).to_string(),
            (day % 52).to_string(),
            "Winter".to_owned(),
            u64::from(day % 7 == 0).to_string(),
            u64::from(day % 28 == 0).to_string(),
            "0".to_owned(),
            u64::from(day % 7 < 5).to_string(),
        ];
        write_row(&mut date_writer, &fields)?;
        write_row(&mut dwdate_writer, &fields)?;
    }
    drop(date_writer);
    drop(dwdate_writer);

    let mut writer = table_writer(directory, "lineorder")?;
    for row in 1..=counts.lineorder {
        let orderkey = (row - 1) / 4 + 1;
        let linenumber = (row - 1) % 4 + 1;
        let custkey = (row - 1) % counts.customer + 1;
        let partkey = (row - 1) % counts.part + 1;
        let suppkey = (row - 1) % counts.supplier + 1;
        let orderdate = (row - 1) % counts.dwdate + 1;
        let quantity = rng.range(1, 50);
        let extended = quantity * 100 + row % 1000;
        let discount = rng.range(0, 10);
        let revenue = extended.saturating_sub(extended * discount / 100);
        write_row(
            &mut writer,
            &[
                orderkey.to_string(),
                linenumber.to_string(),
                custkey.to_string(),
                partkey.to_string(),
                suppkey.to_string(),
                orderdate.to_string(),
                ["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"][(row as usize) % 5]
                    .to_owned(),
                "0".to_owned(),
                quantity.to_string(),
                extended.to_string(),
                (extended * 2).to_string(),
                discount.to_string(),
                revenue.to_string(),
                rng.range(1, 1000).to_string(),
                rng.range(0, 8).to_string(),
                ((orderdate + 30) % counts.dwdate + 1).to_string(),
                ["AIR", "MAIL", "SHIP", "TRUCK"][(row as usize) % 4].to_owned(),
            ],
        )?;
    }
    drop(writer);

    Ok(counts)
}

/// A skewed or uniform value distribution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Skew {
    /// Every value is equally likely.
    Uniform,
    /// Zipf distribution with the given exponent (larger is more skewed).
    Zipf {
        /// Skew exponent, greater than zero.
        exponent: f64,
    },
}

impl Skew {
    /// The default (uniform) distribution.
    pub fn uniform() -> Self {
        Self::Uniform
    }
}

/// Configuration for the ClickBench-like synthetic hits generator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitsConfig {
    /// Number of data rows (the header is extra).
    pub rows: u64,
    /// Deterministic seed.
    pub seed: u64,
    /// Number of distinct counter ids.
    pub counters: u64,
    /// Number of distinct user ids.
    pub users: u64,
    /// Value distribution for counters, users and URLs.
    pub skew: Skew,
}

impl Default for HitsConfig {
    fn default() -> Self {
        Self {
            rows: 100_000,
            seed: 1,
            counters: 1_000,
            users: 10_000,
            skew: Skew::Uniform,
        }
    }
}

impl HitsConfig {
    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), BenchError> {
        if self.rows == 0 {
            return Err(BenchError::Config(
                "hits row count must be greater than zero".to_owned(),
            ));
        }
        if self.counters == 0 || self.users == 0 {
            return Err(BenchError::Config(
                "hits counter and user counts must be greater than zero".to_owned(),
            ));
        }
        if matches!(self.skew, Skew::Zipf { exponent } if !exponent.is_finite() || exponent <= 0.0)
        {
            return Err(BenchError::Config(
                "zipf exponent must be a positive finite number".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The columns written by the synthetic hits generator.
///
/// This is a representative subset of the ClickBench `hits` schema: the
/// column names and value shapes match, and the TSV can be loaded by the
/// ClickBench runner, which infers every column as `text` when no schema file
/// is supplied.
pub fn hits_columns() -> &'static [&'static str] {
    &[
        "WatchID",
        "JavaEnable",
        "Title",
        "GoodEvent",
        "EventTime",
        "EventDate",
        "CounterID",
        "ClientIP",
        "RegionID",
        "UserID",
        "URL",
        "Referer",
        "SearchPhrase",
        "IsRefresh",
        "RefererCategoryID",
        "URLCategoryID",
        "ResolutionWidth",
        "ResolutionHeight",
        "IsMobile",
        "ParamPrice",
        "RefererHash",
        "URLHash",
    ]
}

/// The TSV header line.
pub fn hits_header() -> String {
    hits_columns().join("\t")
}

/// Generates hits rows as TSV text, including the header.
pub fn generate_hits_tsv(config: &HitsConfig) -> Result<String, BenchError> {
    let mut buffer = Vec::new();
    write_hits_to(config, &mut buffer)?;
    String::from_utf8(buffer)
        .map_err(|_| BenchError::Config("hits output was not UTF-8".to_owned()))
}

/// Writes hits rows as TSV to `path`.
pub fn write_hits(config: &HitsConfig, path: &Path) -> Result<(), BenchError> {
    let mut writer = BufWriter::new(File::create(path)?);
    write_hits_to(config, &mut writer)?;
    writer.flush()?;
    Ok(())
}

fn write_hits_to<W: Write>(config: &HitsConfig, writer: &mut W) -> Result<(), BenchError> {
    config.validate()?;
    writeln!(writer, "{}", hits_header())?;
    let mut rng = Rng::new(config.seed ^ 0x4849_5453);
    let counters = SkewSampler::new(config.counters, config.skew)?;
    let users = SkewSampler::new(config.users, config.skew)?;
    let urls = SkewSampler::new(10_000, config.skew)?;
    let referers = SkewSampler::new(5_000, config.skew)?;

    for row in 0..config.rows {
        let counter = counters.sample(&mut rng);
        let user = users.sample(&mut rng);
        let url = urls.sample(&mut rng);
        let referer = referers.sample(&mut rng);
        let event_time = 1_600_000_000 + rng.range(0, 31_536_000);
        let event_date = event_time / 86_400;
        let search = if row % 7 == 0 {
            format!("phrase {url}")
        } else {
            String::new()
        };
        let title = format!("title {row}");
        writeln!(
            writer,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\thttps://example.com/{}\thttps://referer.example/{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            row + 1,
            row % 2,
            title,
            1,
            event_time,
            event_date,
            counter,
            rng.range(0, u32::MAX as u64),
            rng.range(1, 1_000),
            user,
            url,
            referer,
            search,
            row % 5,
            referer % 100,
            url % 100,
            [640, 800, 1024, 1280, 1920][(row as usize) % 5],
            [480, 600, 768, 1024, 1080][(row as usize) % 5],
            u64::from(row % 3 == 0),
            rng.range(0, 100_000),
            rng.next_u64() & i64::MAX as u64,
            rng.next_u64() & i64::MAX as u64,
        )?;
    }
    Ok(())
}

struct SkewSampler {
    size: u64,
    cumulative: Vec<f64>,
    total: f64,
}

impl SkewSampler {
    fn new(n: u64, skew: Skew) -> Result<Self, BenchError> {
        match skew {
            Skew::Uniform => Ok(Self {
                size: n,
                cumulative: Vec::new(),
                total: 0.0,
            }),
            Skew::Zipf { exponent } => {
                let mut cumulative = Vec::with_capacity(n as usize);
                let mut total = 0.0;
                for rank in 1..=n {
                    total += 1.0 / (rank as f64).powf(exponent);
                    cumulative.push(total);
                }
                Ok(Self {
                    size: n,
                    cumulative,
                    total,
                })
            }
        }
    }

    fn sample(&self, rng: &mut Rng) -> u64 {
        if self.cumulative.is_empty() {
            return rng.range(1, self.size);
        }
        let target = (rng.next_u64() as f64 / u64::MAX as f64) * self.total;
        match self
            .cumulative
            .binary_search_by(|value| value.partial_cmp(&target).unwrap_or(Ordering::Less))
        {
            Ok(index) | Err(index) => (index as u64 + 1).min(self.size),
        }
    }
}

/// What the generate command produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerateFormat {
    /// TPC-H `.tbl` files.
    Tpch,
    /// SSB `.tbl` files.
    Ssb,
    /// ClickBench-like TSV.
    Hits,
}

impl GenerateFormat {
    /// Parses `tpch`, `ssb` or `hits`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "tpch" => Some(Self::Tpch),
            "ssb" => Some(Self::Ssb),
            "hits" | "clickbench" => Some(Self::Hits),
            _ => None,
        }
    }

    /// The canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tpch => "tpch",
            Self::Ssb => "ssb",
            Self::Hits => "hits",
        }
    }
}

/// Configuration for the generate command.
#[derive(Clone, Debug, PartialEq)]
pub struct GenerateConfig {
    /// Which dataset to generate.
    pub format: GenerateFormat,
    /// Output directory (TPC-H, SSB) or file (hits).
    pub output: PathBuf,
    /// Scale factor for TPC-H and SSB.
    pub scale: f64,
    /// Deterministic seed.
    pub seed: u64,
    /// Row count override for hits.
    pub rows: Option<u64>,
    /// Value distribution for hits.
    pub skew: Skew,
}

/// A summary of generated data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerateReport {
    /// Dataset name.
    pub kind: String,
    /// Where the data was written.
    pub output: PathBuf,
    /// `(table, rows)` pairs.
    pub tables: Vec<(String, u64)>,
}

impl GenerateReport {
    /// Total rows generated.
    pub fn total(&self) -> u64 {
        self.tables.iter().map(|(_, rows)| rows).sum()
    }

    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        Json::Object(vec![
            ("kind".to_owned(), Json::string(&self.kind)),
            (
                "output".to_owned(),
                Json::string(self.output.display().to_string()),
            ),
            ("total_rows".to_owned(), Json::u64(self.total())),
            (
                "tables".to_owned(),
                Json::Array(
                    self.tables
                        .iter()
                        .map(|(table, rows)| {
                            Json::Object(vec![
                                ("table".to_owned(), Json::string(table)),
                                ("rows".to_owned(), Json::u64(*rows)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders a human-readable table.
    pub fn render_table(&self) -> String {
        let rows: Vec<Vec<String>> = self
            .tables
            .iter()
            .map(|(table, rows)| vec![table.clone(), rows.to_string()])
            .collect();
        let mut out = format!("{} -> {}\n", self.kind, self.output.display());
        out.push_str(&render_table(&["table", "rows"], &rows));
        out.push_str(&format!("\ntotal rows: {}\n", self.total()));
        out
    }
}

/// Runs a generation request.
pub fn run_generate(config: &GenerateConfig) -> Result<GenerateReport, BenchError> {
    match config.format {
        GenerateFormat::Tpch => {
            let counts = generate_tpch(config.scale, config.seed, &config.output)?;
            Ok(GenerateReport {
                kind: "tpch".to_owned(),
                output: config.output.clone(),
                tables: counts
                    .rows()
                    .into_iter()
                    .map(|(table, rows)| (table.to_owned(), rows))
                    .collect(),
            })
        }
        GenerateFormat::Ssb => {
            let counts = generate_ssb(config.scale, config.seed, &config.output)?;
            Ok(GenerateReport {
                kind: "ssb".to_owned(),
                output: config.output.clone(),
                tables: counts
                    .rows()
                    .into_iter()
                    .map(|(table, rows)| (table.to_owned(), rows))
                    .collect(),
            })
        }
        GenerateFormat::Hits => {
            let rows = config.rows.unwrap_or(100_000);
            let hits = HitsConfig {
                rows,
                seed: config.seed,
                skew: config.skew,
                ..HitsConfig::default()
            };
            write_hits(&hits, &config.output)?;
            Ok(GenerateReport {
                kind: "hits".to_owned(),
                output: config.output.clone(),
                tables: vec![("hits".to_owned(), rows)],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rusty_bench_gen_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn tpch_counts_match_official_sf1() {
        let counts = tpch_counts(1.0).unwrap();
        assert_eq!(counts.region, 5);
        assert_eq!(counts.nation, 25);
        assert_eq!(counts.part, 200_000);
        assert_eq!(counts.supplier, 10_000);
        assert_eq!(counts.partsupp, 800_000);
        assert_eq!(counts.customer, 150_000);
        assert_eq!(counts.orders, 1_500_000);
        assert_eq!(counts.lineitem, 6_001_215);
    }

    #[test]
    fn tpch_counts_scale_down() {
        let counts = tpch_counts(0.001).unwrap();
        assert_eq!(counts.region, 5);
        assert_eq!(counts.nation, 25);
        assert_eq!(counts.part, 200);
        assert_eq!(counts.supplier, 10);
        assert_eq!(counts.partsupp, 800);
        assert_eq!(counts.customer, 150);
        assert_eq!(counts.orders, 1_500);
        assert_eq!(counts.lineitem, 6_001);
    }

    #[test]
    fn tpch_counts_reject_bad_scale() {
        assert!(matches!(tpch_counts(0.0), Err(BenchError::Config(_))));
        assert!(matches!(tpch_counts(-1.0), Err(BenchError::Config(_))));
        assert!(matches!(tpch_counts(f64::NAN), Err(BenchError::Config(_))));
    }

    fn read_column(path: &Path, column: usize) -> Vec<u64> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('|').collect();
                fields[column].parse().unwrap()
            })
            .collect()
    }

    #[test]
    fn tpch_generation_is_deterministic() {
        let first = temp_dir("tpch_a");
        let second = temp_dir("tpch_b");
        generate_tpch(0.001, 7, &first).unwrap();
        generate_tpch(0.001, 7, &second).unwrap();
        for table in [
            "region", "nation", "customer", "supplier", "part", "partsupp", "orders", "lineitem",
        ] {
            let left = std::fs::read_to_string(first.join(format!("{table}.tbl"))).unwrap();
            let right = std::fs::read_to_string(second.join(format!("{table}.tbl"))).unwrap();
            assert_eq!(left, right, "{table}");
        }
        let different = temp_dir("tpch_c");
        generate_tpch(0.001, 8, &different).unwrap();
        assert_ne!(
            std::fs::read_to_string(first.join("customer.tbl")).unwrap(),
            std::fs::read_to_string(different.join("customer.tbl")).unwrap()
        );
        std::fs::remove_dir_all(&first).unwrap();
        std::fs::remove_dir_all(&second).unwrap();
        std::fs::remove_dir_all(&different).unwrap();
    }

    #[test]
    fn tpch_generates_a_row_count_per_table() {
        let dir = temp_dir("tpch_rows");
        let counts = generate_tpch(0.001, 1, &dir).unwrap();
        for (table, expected) in counts.rows() {
            let rows = std::fs::read_to_string(dir.join(format!("{table}.tbl")))
                .unwrap()
                .lines()
                .count() as u64;
            assert_eq!(rows, expected, "{table}");
        }
        assert!(dir.join("schema.sql").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tpch_generated_keys_are_referentially_valid() {
        let dir = temp_dir("tpch_keys");
        let counts = generate_tpch(0.001, 2, &dir).unwrap();
        let customers: Vec<u64> = read_column(&dir.join("orders.tbl"), 1);
        assert!(
            customers
                .iter()
                .all(|key| (1..=counts.customer).contains(key))
        );
        let parts: Vec<u64> = read_column(&dir.join("lineitem.tbl"), 1);
        assert!(parts.iter().all(|key| (1..=counts.part).contains(key)));
        let suppliers: Vec<u64> = read_column(&dir.join("lineitem.tbl"), 2);
        assert!(
            suppliers
                .iter()
                .all(|key| (1..=counts.supplier).contains(key))
        );
        let orders: Vec<u64> = read_column(&dir.join("lineitem.tbl"), 0);
        assert!(orders.iter().all(|key| (1..=counts.orders).contains(key)));
        let partsupp_parts: Vec<u64> = read_column(&dir.join("partsupp.tbl"), 0);
        assert!(
            partsupp_parts
                .iter()
                .all(|key| (1..=counts.part).contains(key))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tpch_schema_lists_all_tables() {
        let statements = tpch_schema_sql().join("\n");
        for table in [
            "region", "nation", "part", "supplier", "partsupp", "customer", "orders", "lineitem",
        ] {
            assert!(
                statements.contains(&format!("CREATE TABLE {table}")),
                "{table}"
            );
        }
    }

    #[test]
    fn ssb_counts_scale() {
        let counts = ssb_counts(1.0).unwrap();
        assert_eq!(counts.customer, 300_000);
        assert_eq!(counts.supplier, 2_000);
        assert_eq!(counts.part, 200_000);
        assert_eq!(counts.date, 2_557);
        assert_eq!(counts.dwdate, 2_557);
        assert_eq!(counts.lineorder, 6_000_000);

        let small = ssb_counts(0.001).unwrap();
        assert_eq!(small.customer, 300);
        assert_eq!(small.lineorder, 6_000);
    }

    #[test]
    fn ssb_schema_has_star_tables() {
        let statements = ssb_schema_sql().join("\n");
        for table in [
            "lineorder",
            "customer",
            "supplier",
            "part",
            "date",
            "dwdate",
        ] {
            assert!(
                statements.contains(&format!("CREATE TABLE {table}")),
                "{table}"
            );
        }
    }

    #[test]
    fn ssb_generation_counts_and_keys() {
        let dir = temp_dir("ssb");
        let counts = generate_ssb(0.001, 3, &dir).unwrap();
        for (table, expected) in counts.rows() {
            let rows = std::fs::read_to_string(dir.join(format!("{table}.tbl")))
                .unwrap()
                .lines()
                .count() as u64;
            assert_eq!(rows, expected, "{table}");
        }
        let orderdates: Vec<u64> = read_column(&dir.join("lineorder.tbl"), 5);
        assert!(
            orderdates
                .iter()
                .all(|key| (1..=counts.dwdate).contains(key))
        );
        let custkeys: Vec<u64> = read_column(&dir.join("lineorder.tbl"), 2);
        assert!(
            custkeys
                .iter()
                .all(|key| (1..=counts.customer).contains(key))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hits_header_matches_schema() {
        let header = hits_header();
        assert!(header.starts_with("WatchID\tJavaEnable\tTitle"));
        assert!(header.contains("\tURL\tReferer\tSearchPhrase\t"));
        let config = HitsConfig {
            rows: 5,
            ..HitsConfig::default()
        };
        let tsv = generate_hits_tsv(&config).unwrap();
        let lines: Vec<&str> = tsv.lines().collect();
        assert_eq!(lines.len(), 6);
        let columns = hits_columns().len();
        for line in &lines {
            assert_eq!(line.split('\t').count(), columns);
        }
    }

    #[test]
    fn hits_generation_is_deterministic() {
        let config = HitsConfig {
            rows: 100,
            seed: 99,
            skew: Skew::Zipf { exponent: 1.2 },
            ..HitsConfig::default()
        };
        assert_eq!(
            generate_hits_tsv(&config).unwrap(),
            generate_hits_tsv(&config).unwrap()
        );
        let mut other = config;
        other.seed = 100;
        assert_ne!(
            generate_hits_tsv(&config).unwrap(),
            generate_hits_tsv(&other).unwrap()
        );
    }

    #[test]
    fn zipf_skew_concentrates_values() {
        let uniform = HitsConfig {
            rows: 2_000,
            skew: Skew::Uniform,
            ..HitsConfig::default()
        };
        let zipf = HitsConfig {
            rows: 2_000,
            skew: Skew::Zipf { exponent: 2.0 },
            ..HitsConfig::default()
        };
        let distinct = |tsv: String| {
            let mut values: Vec<&str> = tsv
                .lines()
                .skip(1)
                .map(|line| line.split('\t').nth(6).unwrap())
                .collect();
            values.sort_unstable();
            values.dedup();
            values.len()
        };
        assert!(
            distinct(generate_hits_tsv(&zipf).unwrap())
                < distinct(generate_hits_tsv(&uniform).unwrap())
        );
    }

    #[test]
    fn hits_config_validation() {
        assert!(
            HitsConfig {
                rows: 0,
                ..HitsConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            HitsConfig {
                counters: 0,
                ..HitsConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            HitsConfig {
                skew: Skew::Zipf { exponent: 0.0 },
                ..HitsConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(HitsConfig::default().validate().is_ok());
    }

    #[test]
    fn hits_writer_roundtrips_to_a_file() {
        let dir = temp_dir("hits");
        let path = dir.join("hits.tsv");
        let config = HitsConfig {
            rows: 10,
            ..HitsConfig::default()
        };
        write_hits(&config, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, generate_hits_tsv(&config).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn generate_report_renders() {
        let report = GenerateReport {
            kind: "tpch".to_owned(),
            output: PathBuf::from("out"),
            tables: vec![("region".to_owned(), 5), ("nation".to_owned(), 25)],
        };
        assert_eq!(report.total(), 30);
        assert!(report.render_table().contains("total rows: 30"));
        assert!(report.render_json().contains("\"total_rows\": 30"));
    }

    #[test]
    fn generate_format_parsing() {
        assert_eq!(GenerateFormat::parse("tpch"), Some(GenerateFormat::Tpch));
        assert_eq!(GenerateFormat::parse("ssb"), Some(GenerateFormat::Ssb));
        assert_eq!(GenerateFormat::parse("hits"), Some(GenerateFormat::Hits));
        assert_eq!(
            GenerateFormat::parse("clickbench"),
            Some(GenerateFormat::Hits)
        );
        assert_eq!(GenerateFormat::parse("nope"), None);
        assert_eq!(GenerateFormat::Ssb.name(), "ssb");
    }
}
