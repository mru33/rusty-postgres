//! Parsing of PostgreSQL `pg_regress` schedule files.
//!
//! A schedule is a sequence of groups:
//!
//! ```text
//! # comments and blank lines are ignored
//! test: test_setup
//! test: boolean char name varchar
//! ```
//!
//! Group order is significant: groups run one after another, while the tests
//! inside a group may run concurrently. `--ignore TEST` removes tests from
//! every group (empty groups disappear).

use std::fmt;

/// One `test:` line: a set of tests that may run concurrently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// Test names, in schedule order.
    pub tests: Vec<String>,
}

/// A parsed schedule file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schedule {
    /// Groups in file order.
    pub groups: Vec<Group>,
}

impl Schedule {
    /// Parse schedule text.
    ///
    /// Blank lines and lines whose first non-whitespace character is `#` are
    /// ignored. Every other line must start with `test:` and name at least one
    /// test.
    pub fn parse(text: &str) -> Result<Self, ScheduleError> {
        let mut groups = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(rest) = line.strip_prefix("test:") else {
                return Err(ScheduleError::new(
                    line_number,
                    format!("expected `test:` group, found: {line}"),
                ));
            };
            let tests: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
            if tests.is_empty() {
                return Err(ScheduleError::new(
                    line_number,
                    "`test:` group contains no test names",
                ));
            }
            groups.push(Group { tests });
        }
        Ok(Self { groups })
    }

    /// Return a copy with every ignored test removed.
    ///
    /// Ignored names are matched exactly. Groups that become empty are
    /// dropped.
    pub fn ignoring(&self, ignored: &[String]) -> Self {
        let groups = self
            .groups
            .iter()
            .map(|group| Group {
                tests: group
                    .tests
                    .iter()
                    .filter(|test| !ignored.contains(test))
                    .cloned()
                    .collect(),
            })
            .filter(|group| !group.tests.is_empty())
            .collect();
        Self { groups }
    }

    /// Total number of tests across all groups.
    pub fn test_count(&self) -> usize {
        self.groups.iter().map(|group| group.tests.len()).sum()
    }

    /// Whether any group contains `test`.
    pub fn contains(&self, test: &str) -> bool {
        self.groups
            .iter()
            .any(|group| group.tests.iter().any(|name| name == test))
    }

    /// Execution order: `test_setup` first (once), then the remaining groups.
    ///
    /// Upstream schedules already put `test_setup` in its own first group;
    /// hoisting it makes the setup-then-tests invariant explicit and robust
    /// against hand-written schedules. The setup group runs alone so its
    /// database changes are committed before any test starts.
    pub fn run_order(&self) -> Vec<Vec<String>> {
        let mut setup: Vec<String> = Vec::new();
        let mut groups: Vec<Vec<String>> = Vec::new();
        for group in &self.groups {
            let mut rest = Vec::new();
            for test in &group.tests {
                if test == "test_setup" {
                    if setup.is_empty() {
                        setup.push(test.clone());
                    }
                } else {
                    rest.push(test.clone());
                }
            }
            if !rest.is_empty() {
                groups.push(rest);
            }
        }
        if !setup.is_empty() {
            groups.insert(0, setup);
        }
        groups
    }
}

/// A syntax error in a schedule file, with its 1-based line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleError {
    /// 1-based line number.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
}

impl ScheduleError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "schedule line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ScheduleError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groups_and_skips_comments() {
        let schedule = Schedule::parse("# a comment\n\n  # indented comment\ntest: a b\ntest: c\n")
            .expect("parse");
        assert_eq!(schedule.groups.len(), 2);
        assert_eq!(schedule.groups[0].tests, vec!["a", "b"]);
        assert_eq!(schedule.groups[1].tests, vec!["c"]);
    }

    #[test]
    fn preserves_group_order() {
        let schedule = Schedule::parse("test: z\ntest: y\ntest: x\n").expect("parse");
        let order: Vec<_> = schedule
            .groups
            .iter()
            .map(|group| group.tests[0].as_str())
            .collect();
        assert_eq!(order, vec!["z", "y", "x"]);
    }

    #[test]
    fn accepts_arbitrary_whitespace() {
        let schedule = Schedule::parse("test:   a\t b   c  \n").expect("parse");
        assert_eq!(schedule.groups[0].tests, vec!["a", "b", "c"]);
    }

    #[test]
    fn ignores_tests_and_drops_empty_groups() {
        let schedule = Schedule::parse("test: a b\ntest: b\ntest: c\n").expect("parse");
        let filtered = schedule.ignoring(&["b".to_string()]);
        assert_eq!(filtered.groups.len(), 2);
        assert_eq!(filtered.groups[0].tests, vec!["a"]);
        assert_eq!(filtered.groups[1].tests, vec!["c"]);
    }

    #[test]
    fn rejects_unknown_line_with_line_number() {
        let error = Schedule::parse("# ok\ntest: a\nnonsense\n").expect_err("invalid");
        assert_eq!(error.line, 3);
        assert!(error.to_string().contains("expected `test:`"));
    }

    #[test]
    fn rejects_empty_group() {
        let error = Schedule::parse("test:\n").expect_err("invalid");
        assert_eq!(error.line, 1);
        assert!(error.to_string().contains("no test names"));
    }

    #[test]
    fn setup_is_hoisted_before_other_groups() {
        let schedule = Schedule::parse("test: a b\ntest: test_setup c\ntest: d\n").expect("parse");
        assert_eq!(
            schedule.run_order(),
            vec![
                vec!["test_setup".to_string()],
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string()],
                vec!["d".to_string()],
            ]
        );
    }

    #[test]
    fn setup_appears_only_once() {
        let schedule =
            Schedule::parse("test: test_setup\ntest: a\ntest: test_setup b\n").expect("parse");
        let order = schedule.run_order();
        assert_eq!(order[0], vec!["test_setup".to_string()]);
        assert_eq!(
            order
                .iter()
                .flatten()
                .filter(|test| *test == "test_setup")
                .count(),
            1
        );
    }

    #[test]
    fn counts_and_contains() {
        let schedule = Schedule::parse("test: a b\ntest: c\n").expect("parse");
        assert_eq!(schedule.test_count(), 3);
        assert!(schedule.contains("b"));
        assert!(!schedule.contains("d"));
    }
}
