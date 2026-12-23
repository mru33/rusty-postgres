//! Rows and rendering helpers for a `rustycolumnar_stats` view.

use std::fmt::Write as _;

use crate::part::PartStats;
use crate::table::ColumnarTable;

/// One row of the statistics view, describing one part.
#[derive(Debug, Clone, PartialEq)]
pub struct PartStatsRow {
    /// Part identifier.
    pub part: u64,
    /// Rows in the part, including deleted rows.
    pub rows: u64,
    /// Logical bytes before encoding.
    pub raw_bytes: u64,
    /// Bytes after the recipe, before the LZ4 block stage.
    pub encoded_bytes: u64,
    /// Bytes occupied on storage.
    pub stored_bytes: u64,
    /// `raw_bytes / encoded_bytes`.
    pub compression_ratio: f64,
    /// Recipes chosen per column, formatted as `column:recipe`.
    pub recipes: Vec<String>,
    /// Fraction of chunks with a non-empty zone map.
    pub zone_map_effectiveness: f64,
    /// Serialized delete-vector bytes.
    pub delete_vector_bytes: u64,
    /// Stored MVCC metadata bytes.
    pub mvcc_bytes: u64,
}

impl PartStatsRow {
    /// Builds a row from a part id and its statistics.
    #[must_use]
    pub fn new(part: u64, stats: &PartStats) -> Self {
        let recipes = stats
            .columns
            .iter()
            .flat_map(|column| {
                column
                    .recipes
                    .iter()
                    .map(move |recipe| format!("{}:{}", column.column, recipe.name()))
            })
            .collect();
        Self {
            part,
            rows: stats.row_count,
            raw_bytes: stats.total_raw_bytes,
            encoded_bytes: stats.total_encoded_bytes,
            stored_bytes: stats.stored_bytes,
            compression_ratio: stats.ratio(),
            recipes,
            zone_map_effectiveness: stats.zone_map_effectiveness,
            delete_vector_bytes: stats.delete_vector_bytes,
            mvcc_bytes: stats.mvcc_stored_bytes,
        }
    }
}

/// A materialized `rustycolumnar_stats` view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatsView {
    /// One row per part.
    pub parts: Vec<PartStatsRow>,
}

impl StatsView {
    /// Name of the view.
    pub const NAME: &'static str = "rustycolumnar_stats";

    /// Column names, in render order.
    pub const COLUMNS: [&'static str; 10] = [
        "part",
        "rows",
        "raw_bytes",
        "encoded_bytes",
        "stored_bytes",
        "compression_ratio",
        "recipes",
        "zone_map_effectiveness",
        "delete_vector_bytes",
        "mvcc_bytes",
    ];

    /// Collects the view for a table.
    #[must_use]
    pub fn from_table(table: &ColumnarTable) -> Self {
        let stats = table.part_stats();
        let parts = table
            .parts()
            .iter()
            .zip(stats.iter())
            .map(|(part, stats)| PartStatsRow::new(part.id(), stats))
            .collect();
        Self { parts }
    }

    /// Collects the view from explicit `(part id, statistics)` pairs.
    #[must_use]
    pub fn from_parts(parts: &[(u64, PartStats)]) -> Self {
        Self {
            parts: parts
                .iter()
                .map(|(id, stats)| PartStatsRow::new(*id, stats))
                .collect(),
        }
    }

    /// Renders the view as a tab-separated table with a header.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&Self::COLUMNS.join("\t"));
        out.push('\n');
        for row in &self.parts {
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{:.3}\t{}\t{:.3}\t{}\t{}",
                row.part,
                row.rows,
                row.raw_bytes,
                row.encoded_bytes,
                row.stored_bytes,
                row.compression_ratio,
                row.recipes.join(","),
                row.zone_map_effectiveness,
                row.delete_vector_bytes,
                row.mvcc_bytes
            );
        }
        out
    }

    /// Renders a SQL query against the view.
    #[must_use]
    pub fn render_query(&self) -> String {
        format!(
            "SELECT {} FROM {};\n{}",
            Self::COLUMNS.join(", "),
            Self::NAME,
            self.render()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::Recipe;
    use crate::part::ColumnStats;

    fn fake_stats() -> PartStats {
        PartStats {
            stored_bytes: 1000,
            row_count: 10,
            deleted_rows: 2,
            columns: vec![ColumnStats {
                column: 0,
                chunks: 1,
                rows: 10,
                null_count: 1,
                raw_bytes: 80,
                encoded_bytes: 40,
                compressed_bytes: 30,
                stored_bytes: 900,
                recipes: vec![Recipe::Delta],
                lz4_chunks: 1,
                compression_ratio: 2.0,
            }],
            total_raw_bytes: 80,
            total_encoded_bytes: 40,
            total_compressed_bytes: 30,
            mvcc_raw_bytes: 240,
            mvcc_encoded_bytes: 20,
            mvcc_stored_bytes: 20,
            delete_vector_bytes: 6,
            zone_map_effectiveness: 1.0,
            compression_ratio: 2.0,
        }
    }

    #[test]
    fn row_fields_come_from_part_stats() {
        let stats = fake_stats();
        let row = PartStatsRow::new(7, &stats);
        assert_eq!(row.part, 7);
        assert_eq!(row.rows, 10);
        assert_eq!(row.raw_bytes, 80);
        assert_eq!(row.encoded_bytes, 40);
        assert_eq!(row.stored_bytes, 1000);
        assert_eq!(row.compression_ratio, 2.0);
        assert_eq!(row.recipes, vec!["0:delta".to_owned()]);
        assert_eq!(row.mvcc_bytes, 20);
    }

    #[test]
    fn rendering_contains_header_and_values() {
        let view = StatsView::from_parts(&[(1, fake_stats())]);
        let text = view.render();
        assert!(text.starts_with("part\trows\traw_bytes"));
        assert!(text.contains("1\t10\t80\t40\t1000\t2.000"));
        assert!(text.contains("0:delta"));
        let query = view.render_query();
        assert!(query.starts_with("SELECT part, rows"));
        assert!(query.contains("FROM rustycolumnar_stats"));
    }
}
