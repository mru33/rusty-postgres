//! Parsing and rendering for PostgreSQL isolation test specifications.
//!
//! A `.spec` file declares a setup script, an optional teardown script, one or
//! more named sessions, and the permutations to run:
//!
//! ```text
//! setup { CREATE TABLE t (k int); }
//! teardown { DROP TABLE t; }
//!
//! session s1
//! setup { BEGIN; }
//! step s1a { INSERT INTO t VALUES (1); }
//! step s1b { COMMIT; }
//!
//! session s2
//! step s2a { SELECT * FROM t; }
//!
//! permutation s1a s2a s1b
//! ```
//!
//! `step "name" { SQL }` at top level declares a global step that runs on a
//! dedicated control connection. SQL block bodies are kept verbatim apart
//! from trimming the whitespace that surrounds them.

use std::fmt;

/// One SQL step declared inside a session or at top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Step name, unique across the specification.
    pub name: String,
    /// SQL text, verbatim.
    pub sql: String,
}

/// A named session with its own connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Session name.
    pub name: String,
    /// SQL run on this session before every permutation.
    pub setup: Option<String>,
    /// SQL run on this session after every permutation.
    pub teardown: Option<String>,
    /// Steps owned by this session.
    pub steps: Vec<Step>,
}

/// A blocker attached to a permutation step, as written in parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// `(*)`: report the step as waiting once.
    Once,
    /// `(other_step)`: wait for another step.
    Step(String),
    /// `(other_step notices N)`: wait for notices from another step.
    Notices {
        /// Referenced step.
        step: String,
        /// Number of notices to wait for.
        count: u32,
    },
}

/// One entry of a permutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermutationStep {
    /// Referenced step name.
    pub name: String,
    /// Parsed blocker annotations.
    pub blockers: Vec<Blocker>,
}

/// A permutation: an ordered list of steps across sessions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Permutation {
    /// Steps in execution order.
    pub steps: Vec<PermutationStep>,
}

/// A parsed isolation specification.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Spec {
    /// Global setup blocks, run in order before every permutation.
    pub setups: Vec<String>,
    /// Global teardown block, run after every permutation.
    pub teardown: Option<String>,
    /// Named sessions.
    pub sessions: Vec<Session>,
    /// Steps declared outside any session; they run on a control connection.
    pub global_steps: Vec<Step>,
    /// Permutations to execute.
    pub permutations: Vec<Permutation>,
}

impl Spec {
    /// Find a step by name, searching sessions in order and then global steps.
    pub fn step(&self, name: &str) -> Option<&Step> {
        self.sessions
            .iter()
            .flat_map(|session| session.steps.iter())
            .find(|step| step.name == name)
            .or_else(|| self.global_steps.iter().find(|step| step.name == name))
    }

    /// The session that owns `step`, or `"global"` for a global step.
    pub fn session_of(&self, step: &str) -> Option<&str> {
        for session in &self.sessions {
            if session.steps.iter().any(|candidate| candidate.name == step) {
                return Some(&session.name);
            }
        }
        if self
            .global_steps
            .iter()
            .any(|candidate| candidate.name == step)
        {
            return Some("global");
        }
        None
    }
}

/// A specification syntax error with a 1-based line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecError {
    /// Line where the problem was detected.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
}

impl SpecError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "spec line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for SpecError {}

/// Parse an isolation `.spec` file.
pub fn parse_spec(text: &str) -> Result<Spec, SpecError> {
    Parser::new(text).parse()
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn parse(mut self) -> Result<Spec, SpecError> {
        let mut spec = Spec::default();
        loop {
            self.skip();
            if self.pos >= self.bytes.len() {
                break;
            }
            let word = self
                .word()
                .ok_or_else(|| self.error("expected a keyword"))?;
            match word {
                "setup" => spec.setups.push(self.block()?),
                "teardown" => {
                    if spec.teardown.is_some() {
                        return Err(self.error("duplicate teardown block"));
                    }
                    spec.teardown = Some(self.block()?);
                }
                "session" => spec.sessions.push(self.session()?),
                "step" => spec.global_steps.push(self.step()?),
                "permutation" => spec.permutations.push(self.permutation()?),
                other => {
                    return Err(self.error(format!("unexpected keyword: {other}")));
                }
            }
        }
        let mut seen: Vec<&str> = Vec::new();
        for step in spec
            .sessions
            .iter()
            .flat_map(|session| session.steps.iter())
            .chain(spec.global_steps.iter())
        {
            if seen.contains(&step.name.as_str()) {
                return Err(SpecError::new(
                    self.line,
                    format!("duplicate step name: {}", step.name),
                ));
            }
            seen.push(&step.name);
        }
        Ok(spec)
    }

    fn session(&mut self) -> Result<Session, SpecError> {
        let name = self.identifier()?;
        let mut setup = None;
        let mut teardown = None;
        let mut steps = Vec::new();
        loop {
            let saved = (self.pos, self.line);
            self.skip();
            let Some(word) = self.peek_word() else {
                break;
            };
            match word {
                "setup" if setup.is_none() => {
                    self.word();
                    setup = Some(self.block()?);
                }
                "step" => {
                    self.word();
                    steps.push(self.step()?);
                }
                "teardown" if teardown.is_none() => {
                    self.word();
                    teardown = Some(self.block()?);
                }
                _ => {
                    self.pos = saved.0;
                    self.line = saved.1;
                    break;
                }
            }
        }
        Ok(Session {
            name,
            setup,
            teardown,
            steps,
        })
    }

    fn step(&mut self) -> Result<Step, SpecError> {
        let name = self.identifier()?;
        let sql = self.block()?;
        Ok(Step { name, sql })
    }

    fn permutation(&mut self) -> Result<Permutation, SpecError> {
        let mut steps = Vec::new();
        loop {
            let saved = (self.pos, self.line);
            self.skip();
            if self.pos >= self.bytes.len() {
                break;
            }
            if self.bytes[self.pos] != b'"' {
                let Some(word) = self.peek_word() else {
                    self.pos = saved.0;
                    self.line = saved.1;
                    break;
                };
                if matches!(
                    word,
                    "permutation" | "session" | "setup" | "teardown" | "step"
                ) {
                    self.pos = saved.0;
                    self.line = saved.1;
                    break;
                }
            }
            let name = self.identifier()?;
            let mut blockers = Vec::new();
            self.skip();
            if self.bytes.get(self.pos) == Some(&b'(') {
                let start = self.pos + 1;
                let close = self.text[start..]
                    .find(')')
                    .map(|offset| start + offset)
                    .ok_or_else(|| self.error("unterminated blocker list"))?;
                blockers = self.blockers(&self.text[start..close])?;
                self.pos = close + 1;
            }
            steps.push(PermutationStep { name, blockers });
        }
        if steps.is_empty() {
            return Err(self.error("permutation has no steps"));
        }
        Ok(Permutation { steps })
    }

    fn blockers(&self, text: &str) -> Result<Vec<Blocker>, SpecError> {
        let mut parsed = Vec::new();
        for blocker in text.split(',') {
            let blocker = blocker.trim();
            if blocker.is_empty() {
                continue;
            }
            if blocker == "*" {
                parsed.push(Blocker::Once);
                continue;
            }
            let mut words = blocker.split_whitespace();
            let step = words
                .next()
                .ok_or_else(|| self.error("empty blocker"))?
                .to_string();
            match words.next() {
                None => parsed.push(Blocker::Step(step)),
                Some("notices") => {
                    let count = words
                        .next()
                        .and_then(|value| value.parse::<u32>().ok())
                        .ok_or_else(|| self.error(format!("invalid notice blocker: {blocker}")))?;
                    parsed.push(Blocker::Notices { step, count });
                }
                Some(other) => {
                    return Err(self.error(format!("unknown blocker type: {other}")));
                }
            }
        }
        Ok(parsed)
    }

    fn identifier(&mut self) -> Result<String, SpecError> {
        self.skip();
        if self.bytes.get(self.pos) == Some(&b'"') {
            self.pos += 1;
            let mut value = String::new();
            loop {
                match self.bytes.get(self.pos) {
                    None => return Err(self.error("unterminated quoted identifier")),
                    Some(b'"') => {
                        if self.bytes.get(self.pos + 1) == Some(&b'"') {
                            value.push('"');
                            self.pos += 2;
                        } else {
                            self.pos += 1;
                            return Ok(value);
                        }
                    }
                    Some(b'\n') => {
                        return Err(self.error("unexpected newline in quoted identifier"));
                    }
                    Some(_) => {
                        let ch = self.text[self.pos..].chars().next().expect("non-empty");
                        value.push(ch);
                        self.pos += ch.len_utf8();
                    }
                }
            }
        }
        self.word()
            .map(str::to_string)
            .ok_or_else(|| self.error("expected an identifier"))
    }

    fn block(&mut self) -> Result<String, SpecError> {
        self.skip();
        if self.bytes.get(self.pos) != Some(&b'{') {
            return Err(self.error("expected `{`"));
        }
        self.pos += 1;
        let start = self.pos;
        let end = self.text[start..]
            .find('}')
            .map(|offset| start + offset)
            .ok_or_else(|| self.error("unterminated SQL block"))?;
        let content = self.text[start..end].trim().to_string();
        self.line += self.text[start..end].matches('\n').count();
        self.pos = end + 1;
        Ok(content)
    }

    fn skip(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'\n' => {
                    self.line += 1;
                    self.pos += 1;
                }
                b' ' | b'\t' | b'\r' | b'\x0c' => self.pos += 1,
                b'#' => {
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn peek_word(&mut self) -> Option<&'a str> {
        self.skip();
        let start = self.pos;
        let end = self.word_end(start);
        (end > start).then(|| &self.text[start..end])
    }

    fn word(&mut self) -> Option<&'a str> {
        self.skip();
        let start = self.pos;
        let end = self.word_end(start);
        if end == start {
            return None;
        }
        self.pos = end;
        Some(&self.text[start..end])
    }

    fn word_end(&self, start: usize) -> usize {
        let mut end = start;
        while end < self.bytes.len()
            && (self.bytes[end].is_ascii_alphanumeric() || self.bytes[end] == b'_')
        {
            end += 1;
        }
        end
    }

    fn error(&self, message: impl Into<String>) -> SpecError {
        SpecError::new(self.line, message)
    }
}

/// Per-step outcome recorded by the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    /// The statement completed without a server error.
    Ok,
    /// The statement reported a server error or the session died.
    Error,
}

impl StepStatus {
    /// The annotation line written after a step's output.
    pub fn annotation(self) -> &'static str {
        match self {
            Self::Ok => "statement ok",
            Self::Error => "statement error",
        }
    }
}

/// Incrementally builds the textual output of one permutation.
#[derive(Debug, Clone)]
pub struct PermutationLog {
    text: String,
    errors: Vec<(String, String)>,
    timed_out: Option<String>,
}

impl PermutationLog {
    /// Start a log with the `starting permutation:` header.
    pub fn new(permutation: &Permutation) -> Self {
        let names: Vec<&str> = permutation
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect();
        Self {
            text: format!("\nstarting permutation: {}\n", names.join(" ")),
            errors: Vec::new(),
            timed_out: None,
        }
    }

    /// Append output produced by setup or session setup.
    pub fn setup_output(&mut self, output: &str) {
        self.append_raw(output);
    }

    /// Append output produced by teardown.
    pub fn teardown_output(&mut self, output: &str) {
        self.append_raw(output);
    }

    /// Record a step header, marking it as waiting when it did not finish.
    pub fn step(&mut self, name: &str, sql: &str, waiting: bool) {
        self.text.push_str("step ");
        self.text.push_str(name);
        self.text.push_str(": ");
        self.text.push_str(sql);
        if waiting {
            self.text.push_str(" <waiting ...>");
        }
        self.text.push('\n');
    }

    /// Record that a previously waiting step completed.
    pub fn completed(&mut self, name: &str) {
        self.text.push_str("step ");
        self.text.push_str(name);
        self.text.push_str(": <... completed>\n");
    }

    /// Append a step's output and its `statement ok/error` annotation.
    pub fn output(&mut self, output: &str, status: StepStatus) {
        self.append_raw(output);
        self.text.push_str(status.annotation());
        self.text.push('\n');
    }

    /// Record an error attributed to one or more steps.
    pub fn error(&mut self, step: &str, message: &str) {
        self.errors.push((step.to_string(), message.to_string()));
    }

    /// Record that the permutation exceeded its deadline.
    pub fn timeout(&mut self, message: impl Into<String>) {
        self.timed_out = Some(message.into());
    }

    /// Whether any error was recorded.
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Whether the permutation timed out.
    pub fn timed_out(&self) -> bool {
        self.timed_out.is_some()
    }

    /// Render the complete log.
    pub fn render(&self) -> String {
        let mut out = self.text.clone();
        if !self.errors.is_empty() {
            let mut names: Vec<&str> = Vec::new();
            for (step, _) in &self.errors {
                if !names.contains(&step.as_str()) {
                    names.push(step);
                }
            }
            let message = &self.errors[0].1;
            out.push_str(&format!("error in steps {}: {message}\n", names.join(" ")));
        }
        if let Some(message) = &self.timed_out {
            out.push_str(&format!("error: {message}\n"));
        }
        out
    }

    fn append_raw(&mut self, output: &str) {
        if output.is_empty() {
            return;
        }
        self.text.push_str(output);
        if !output.ends_with('\n') {
            self.text.push('\n');
        }
    }
}

/// Remove annotation lines inserted by [`PermutationLog`].
///
/// The remaining text is what upstream `pg_isolation_regress` expected files
/// contain, so comparisons against upstream goldens stay meaningful.
pub fn project_annotations(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line == "statement ok"
            || line == "statement error"
            || line.starts_with("error in steps ")
        {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# a comment
setup
{
  CREATE TABLE foo (key int PRIMARY KEY, value int);
  INSERT INTO foo VALUES (1, 1);
}

teardown { DROP TABLE foo; }

session s1
setup { BEGIN; }
step s1s { SAVEPOINT f; }
step s1u { UPDATE foo SET key = 2; } # obtain KEY REVOKE
step s1c { COMMIT; }

session s2
step s2l { SELECT * FROM foo FOR KEY SHARE; }
step s2c { COMMIT; }

permutation s1s s1u s1c s2l s2c
permutation s2l s1s s1u s2c s1c
";

    #[test]
    fn parses_setup_teardown_and_sessions() {
        let spec = parse_spec(SAMPLE).expect("parse");
        assert_eq!(spec.setups.len(), 1);
        assert!(spec.setups[0].starts_with("CREATE TABLE foo"));
        assert_eq!(spec.teardown.as_deref(), Some("DROP TABLE foo;"));
        assert_eq!(spec.sessions.len(), 2);
        assert_eq!(spec.sessions[0].name, "s1");
        assert_eq!(spec.sessions[0].setup.as_deref(), Some("BEGIN;"));
        assert_eq!(spec.sessions[0].steps.len(), 3);
        assert_eq!(spec.sessions[1].steps[0].name, "s2l");
    }

    #[test]
    fn keeps_sql_verbatim() {
        let spec = parse_spec(SAMPLE).expect("parse");
        assert_eq!(spec.sessions[0].steps[1].sql, "UPDATE foo SET key = 2;");
        assert_eq!(
            spec.sessions[1].steps[0].sql,
            "SELECT * FROM foo FOR KEY SHARE;"
        );
    }

    #[test]
    fn parses_permutations_in_order() {
        let spec = parse_spec(SAMPLE).expect("parse");
        assert_eq!(spec.permutations.len(), 2);
        let names: Vec<&str> = spec.permutations[1]
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect();
        assert_eq!(names, vec!["s2l", "s1s", "s1u", "s2c", "s1c"]);
    }

    #[test]
    fn parses_global_steps() {
        let spec = parse_spec("step g1 { SELECT 1; }\npermutation g1\n").expect("parse");
        assert_eq!(spec.global_steps.len(), 1);
        assert_eq!(spec.global_steps[0].name, "g1");
        assert_eq!(spec.session_of("g1"), Some("global"));
        assert_eq!(
            spec.step("g1").map(|step| step.sql.as_str()),
            Some("SELECT 1;")
        );
    }

    #[test]
    fn parses_quoted_names_and_blockers() {
        let spec = parse_spec(
            "session \"my session\"\nstep \"a step\" { SELECT 1; }\n\
             permutation \"a step\"(*) \"a step\"(other, x notices 2)\n",
        )
        .expect("parse");
        assert_eq!(spec.sessions[0].name, "my session");
        let permutation = &spec.permutations[0];
        assert_eq!(permutation.steps[0].blockers, vec![Blocker::Once]);
        assert_eq!(
            permutation.steps[1].blockers,
            vec![
                Blocker::Step("other".to_string()),
                Blocker::Notices {
                    step: "x".to_string(),
                    count: 2
                }
            ]
        );
    }

    #[test]
    fn parses_multiline_permutations() {
        let spec = parse_spec(
            "session s1\nstep a { SELECT 1; }\nstep b { SELECT 2; }\n\
             permutation a\n  b a\n",
        )
        .expect("parse");
        let names: Vec<&str> = spec.permutations[0]
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b", "a"]);
    }

    #[test]
    fn rejects_duplicate_step_names() {
        let error = parse_spec("session s1\nstep a { SELECT 1; }\nstep a { SELECT 2; }\n")
            .expect_err("duplicate");
        assert!(error.to_string().contains("duplicate step name"));
    }

    #[test]
    fn rejects_unterminated_block_with_line_number() {
        let error = parse_spec("session s1\nstep a { SELECT 1;\n").expect_err("invalid");
        assert_eq!(error.line, 2);
        assert!(error.to_string().contains("unterminated SQL block"));
    }

    #[test]
    fn rejects_unknown_keyword() {
        let error = parse_spec("nonsense\n").expect_err("invalid");
        assert_eq!(error.line, 1);
        assert!(error.to_string().contains("unexpected keyword"));
    }

    #[test]
    fn renders_step_headers_and_annotations() {
        let permutation = Permutation {
            steps: vec![
                PermutationStep {
                    name: "s1".to_string(),
                    blockers: Vec::new(),
                },
                PermutationStep {
                    name: "s2".to_string(),
                    blockers: Vec::new(),
                },
            ],
        };
        let mut log = PermutationLog::new(&permutation);
        log.step("s1", "SELECT 1;", false);
        log.output("1\n", StepStatus::Ok);
        log.step("s2", "SELECT 2;", true);
        log.completed("s2");
        log.output("ERROR: boom\n", StepStatus::Error);
        log.error("s2", "ERROR: boom");
        let text = log.render();
        assert!(
            text.starts_with("\nstarting permutation: s1 s2\n"),
            "{text}"
        );
        assert!(
            text.contains("step s1: SELECT 1;\n1\nstatement ok\n"),
            "{text}"
        );
        assert!(
            text.contains("step s2: SELECT 2; <waiting ...>\n"),
            "{text}"
        );
        assert!(text.contains("step s2: <... completed>\n"), "{text}");
        assert!(text.contains("statement error\n"), "{text}");
        assert!(text.contains("error in steps s2: ERROR: boom\n"), "{text}");
    }

    #[test]
    fn annotation_projection_keeps_upstream_text() {
        let text = "step s1: SELECT 1;\n1\nstatement ok\nstep s2: SELECT 2;\nERROR: x\nstatement error\nerror in steps s2: ERROR: x\n";
        assert_eq!(
            project_annotations(text),
            "step s1: SELECT 1;\n1\nstep s2: SELECT 2;\nERROR: x\n"
        );
    }
}
