//! A small in-house unified diff generator.
//!
//! The harness must not depend on external crates, so this module implements
//! a longest-common-subsequence diff over lines and renders it in the familiar
//! unified format (`---`, `+++`, `@@ ... @@`). Very large inputs fall back to a
//! coarse delete-then-insert diff to bound memory use.

/// Default number of context lines around a change.
pub const DEFAULT_CONTEXT: usize = 3;

/// Upper bound on LCS table cells before falling back to a coarse diff.
const MAX_LCS_CELLS: usize = 16_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edit {
    Equal,
    Delete,
    Insert,
}

#[derive(Debug, Clone)]
struct Row {
    kind: Edit,
    text: String,
    old_before: usize,
    new_before: usize,
}

/// Render a unified diff between `old` and `new`.
///
/// `old_name` and `new_name` are used for the `---`/`+++` header lines.
/// Returns an empty string when the inputs are identical.
pub fn unified_diff(
    old_name: &str,
    new_name: &str,
    old: &str,
    new: &str,
    context: usize,
) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let edits = diff_lines(&old_lines, &new_lines);
    let rows = build_rows(&old_lines, &new_lines, &edits);
    let hunks = hunk_ranges(&rows, context);
    if hunks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("--- ");
    out.push_str(old_name);
    out.push('\n');
    out.push_str("+++ ");
    out.push_str(new_name);
    out.push('\n');
    for (start, end) in hunks {
        let slice = &rows[start..end];
        let old_len = slice.iter().filter(|r| r.kind != Edit::Insert).count();
        let new_len = slice.iter().filter(|r| r.kind != Edit::Delete).count();
        let old_start = if old_len == 0 {
            slice[0].old_before
        } else {
            slice[0].old_before + 1
        };
        let new_start = if new_len == 0 {
            slice[0].new_before
        } else {
            slice[0].new_before + 1
        };
        out.push_str("@@ -");
        out.push_str(&range(old_start, old_len));
        out.push_str(" +");
        out.push_str(&range(new_start, new_len));
        out.push_str(" @@\n");
        for row in slice {
            let prefix = match row.kind {
                Edit::Equal => ' ',
                Edit::Delete => '-',
                Edit::Insert => '+',
            };
            out.push(prefix);
            out.push_str(&row.text);
            out.push('\n');
        }
    }
    out
}

fn range(start: usize, len: usize) -> String {
    if len == 1 {
        format!("{start}")
    } else {
        format!("{start},{len}")
    }
}

fn build_rows(old: &[&str], new: &[&str], edits: &[Edit]) -> Vec<Row> {
    let mut rows = Vec::with_capacity(edits.len());
    let mut old_before = 0;
    let mut new_before = 0;
    for edit in edits {
        let text = match edit {
            Edit::Equal => old[old_before],
            Edit::Delete => old[old_before],
            Edit::Insert => new[new_before],
        };
        rows.push(Row {
            kind: *edit,
            text: text.to_string(),
            old_before,
            new_before,
        });
        match edit {
            Edit::Equal => {
                old_before += 1;
                new_before += 1;
            }
            Edit::Delete => old_before += 1,
            Edit::Insert => new_before += 1,
        }
    }
    rows
}

fn hunk_ranges(rows: &[Row], context: usize) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if row.kind == Edit::Equal {
            continue;
        }
        let start = index.saturating_sub(context);
        let end = (index + context + 1).min(rows.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }
    ranges
}

fn diff_lines(old: &[&str], new: &[&str]) -> Vec<Edit> {
    if old.is_empty() {
        return vec![Edit::Insert; new.len()];
    }
    if new.is_empty() {
        return vec![Edit::Delete; old.len()];
    }
    if old.len().saturating_mul(new.len()) > MAX_LCS_CELLS {
        return coarse_diff(old, new);
    }
    lcs_diff(old, new)
}

fn lcs_diff(old: &[&str], new: &[&str]) -> Vec<Edit> {
    let n = old.len();
    let m = new.len();
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if old[i] == new[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut edits = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            edits.push(Edit::Equal);
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            edits.push(Edit::Delete);
            i += 1;
        } else {
            edits.push(Edit::Insert);
            j += 1;
        }
    }
    while i < n {
        edits.push(Edit::Delete);
        i += 1;
    }
    while j < m {
        edits.push(Edit::Insert);
        j += 1;
    }
    edits
}

fn coarse_diff(old: &[&str], new: &[&str]) -> Vec<Edit> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mut edits = Vec::with_capacity(old.len() + new.len());
    push_n(&mut edits, Edit::Equal, prefix);
    push_n(&mut edits, Edit::Delete, old.len() - prefix - suffix);
    push_n(&mut edits, Edit::Insert, new.len() - prefix - suffix);
    push_n(&mut edits, Edit::Equal, suffix);
    edits
}

fn push_n(edits: &mut Vec<Edit>, edit: Edit, count: usize) {
    for _ in 0..count {
        edits.push(edit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_produce_no_diff() {
        assert_eq!(
            unified_diff("a", "b", "one\ntwo\n", "one\ntwo\n", DEFAULT_CONTEXT),
            ""
        );
    }

    #[test]
    fn changed_line_is_replaced() {
        let diff = unified_diff("expected", "actual", "a\nb\nc\n", "a\nB\nc\n", 3);
        assert!(diff.starts_with("--- expected\n+++ actual\n"));
        assert!(diff.contains("@@ -1,3 +1,3 @@\n"));
        assert!(diff.contains("-b\n"));
        assert!(diff.contains("+B\n"));
        assert!(diff.contains(" a\n"));
    }

    #[test]
    fn insertion_is_reported() {
        let diff = unified_diff("e", "a", "a\nb\n", "a\nx\nb\n", 3);
        assert!(diff.contains("+x\n"));
        assert!(diff.contains("@@ -1,2 +1,3 @@\n"));
    }

    #[test]
    fn deletion_is_reported() {
        let diff = unified_diff("e", "a", "a\nx\nb\n", "a\nb\n", 3);
        assert!(diff.contains("-x\n"));
        assert!(diff.contains("@@ -1,3 +1,2 @@\n"));
    }

    #[test]
    fn insertion_into_empty_file_uses_zero_start() {
        let diff = unified_diff("e", "a", "", "x\n", 3);
        assert!(diff.contains("@@ -0,0 +1 @@\n"), "{diff}");
        assert!(diff.contains("+x\n"));
    }

    #[test]
    fn distant_changes_get_separate_hunks() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n";
        let diff = unified_diff("e", "a", old, new, 1);
        assert_eq!(diff.matches("@@ ").count(), 2, "{diff}");
    }

    #[test]
    fn nearby_changes_merge_into_one_hunk() {
        let old = "1\n2\n3\n4\n5\n";
        let new = "one\n2\n3\n4\nfive\n";
        let diff = unified_diff("e", "a", old, new, 3);
        assert_eq!(diff.matches("@@ ").count(), 1, "{diff}");
    }
}
