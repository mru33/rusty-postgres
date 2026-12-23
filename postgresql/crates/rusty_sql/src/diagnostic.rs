//! Structured SQL diagnostics and their text rendering.
//!
//! A [`Diagnostic`] carries a SQLSTATE-like code, a severity, a message,
//! source labels, nested child diagnostics and suggestions. [`Diagnostic::render`]
//! produces PostgreSQL-style output with `LINE n:` excerpts and carets, while
//! [`Diagnostic::to_plain_text`] produces a JSON-ish plain-text form suitable
//! for logs.
//!
//! Existing [`ParseError`] values convert into a diagnostic with
//! `Diagnostic::from`.

use std::fmt;

use crate::parser::ParseError;
use crate::span::Span;

/// The severity of a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLevel {
    /// A fatal error.
    Error,
    /// A warning.
    Warning,
    /// An informational notice.
    Notice,
}

impl DiagnosticLevel {
    /// Returns the upper-case name of the level.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Notice => "NOTICE",
        }
    }
}

/// One source location attached to a [`Diagnostic`].
///
/// The line fields are optional: they are filled in by [`SpanLabel::with_source`]
/// when the original SQL text is available, and are what allows
/// [`Diagnostic::render`] to print `LINE n:` excerpts with carets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanLabel {
    /// The byte range this label points at.
    pub span: Span,
    /// Optional explanatory text printed next to the caret.
    pub label: Option<String>,
    /// Whether this is the primary location of the diagnostic.
    pub primary: bool,
    /// One-based line number, when known.
    pub line_number: Option<usize>,
    /// Byte offset of the start of that line.
    pub line_start: Option<usize>,
    /// Text of that line, without the trailing newline.
    pub line_text: Option<String>,
}

impl SpanLabel {
    /// Creates a label for `span`.
    #[must_use]
    pub fn new(span: Span) -> Self {
        Self {
            span,
            label: None,
            primary: false,
            line_number: None,
            line_start: None,
            line_text: None,
        }
    }

    /// Creates a primary label for `span`.
    #[must_use]
    pub fn primary(span: Span) -> Self {
        Self {
            primary: true,
            ..Self::new(span)
        }
    }

    /// Attaches explanatory text to the label.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Fills in the line information from the original source text.
    #[must_use]
    pub fn with_source(mut self, source: &str) -> Self {
        let mut start = self.span.start.min(source.len());
        while start > 0 && !source.is_char_boundary(start) {
            start -= 1;
        }
        let line_start = source
            .get(..start)
            .and_then(|prefix| prefix.rfind('\n'))
            .map_or(0, |index| index + 1);
        let line_end = source
            .get(start..)
            .and_then(|rest| rest.find('\n'))
            .map_or(source.len(), |index| start + index);
        let line_number = source.get(..start).map_or(1, |prefix| {
            prefix.bytes().filter(|byte| *byte == b'\n').count() + 1
        });
        self.line_number = Some(line_number);
        self.line_start = Some(line_start);
        self.line_text = source.get(line_start..line_end).map(ToString::to_string);
        self
    }
}

/// A structured SQL diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// SQLSTATE-like code, for example `42601` for a syntax error.
    pub code: String,
    /// Severity.
    pub level: DiagnosticLevel,
    /// The main message.
    pub message: String,
    /// Source labels.
    pub spans: Vec<SpanLabel>,
    /// Nested diagnostics (rendered as `DETAIL` lines).
    pub children: Vec<Diagnostic>,
    /// Suggested fixes (rendered as `HINT` lines).
    pub suggestions: Vec<String>,
}

impl Diagnostic {
    /// Creates an error diagnostic.
    #[must_use]
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            level: DiagnosticLevel::Error,
            message: message.into(),
            spans: Vec::new(),
            children: Vec::new(),
            suggestions: Vec::new(),
        }
    }

    /// Creates a warning diagnostic.
    #[must_use]
    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level: DiagnosticLevel::Warning,
            ..Self::error(code, message)
        }
    }

    /// Creates a notice diagnostic.
    #[must_use]
    pub fn notice(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level: DiagnosticLevel::Notice,
            ..Self::error(code, message)
        }
    }

    /// Adds a source label.
    #[must_use]
    pub fn with_span(mut self, span: SpanLabel) -> Self {
        self.spans.push(span);
        self
    }

    /// Adds a nested diagnostic.
    #[must_use]
    pub fn with_child(mut self, child: Diagnostic) -> Self {
        self.children.push(child);
        self
    }

    /// Adds a suggestion.
    #[must_use]
    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestions.push(suggestion.into());
        self
    }

    /// Fills in line information for every label from the original source.
    #[must_use]
    pub fn with_source(mut self, source: &str) -> Self {
        self.spans = self
            .spans
            .into_iter()
            .map(|label| label.with_source(source))
            .collect();
        self.children = self
            .children
            .into_iter()
            .map(|child| child.with_source(source))
            .collect();
        self
    }

    /// Renders the diagnostic in PostgreSQL style, with `LINE n:` excerpts and
    /// carets for labels that know their source line.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(self.level.as_str());
        out.push_str(": ");
        out.push_str(&self.message);
        out.push('\n');
        for label in &self.spans {
            Self::render_label(&mut out, label);
        }
        for child in &self.children {
            out.push_str("DETAIL: ");
            out.push_str(&child.message);
            out.push('\n');
            for label in &child.spans {
                Self::render_label(&mut out, label);
            }
        }
        for suggestion in &self.suggestions {
            out.push_str("HINT: ");
            out.push_str(suggestion);
            out.push('\n');
        }
        out
    }

    fn render_label(out: &mut String, label: &SpanLabel) {
        let (Some(number), Some(line_start), Some(text)) = (
            label.line_number,
            label.line_start,
            label.line_text.as_deref(),
        ) else {
            out.push_str(&format!("at byte {}\n", label.span.start));
            return;
        };
        out.push_str(&format!("LINE {number}: {text}\n"));
        let mut offset = label.span.start.saturating_sub(line_start).min(text.len());
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let column = text
            .get(..offset)
            .map_or(0, |prefix| prefix.chars().count());
        let available = text
            .get(offset..)
            .map_or(1, |rest| rest.chars().count())
            .max(1);
        let width = label.span.len().max(1).min(available).max(1);
        out.push_str(&" ".repeat(column));
        out.push_str(&"^".repeat(width));
        if let Some(text) = &label.label {
            out.push(' ');
            out.push_str(text);
        }
        out.push('\n');
    }

    /// Renders the diagnostic as a JSON-ish plain-text document.
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        self.write_plain(&mut out, 0);
        out
    }

    fn write_plain(&self, out: &mut String, indent: usize) {
        let pad = "  ".repeat(indent);
        let inner = "  ".repeat(indent + 1);
        out.push_str("Diagnostic {\n");
        out.push_str(&format!("{inner}code: {},\n", quote(&self.code)));
        out.push_str(&format!("{inner}level: {},\n", self.level.as_str()));
        out.push_str(&format!("{inner}message: {},\n", quote(&self.message)));
        out.push_str(&format!("{inner}spans: [\n"));
        for label in &self.spans {
            out.push_str(&format!(
                "{inner}  SpanLabel {{ start: {}, end: {}, primary: {}, label: {} }},\n",
                label.span.start,
                label.span.end,
                label.primary,
                label.label.as_deref().map_or_else(
                    || "None".to_string(),
                    |text| format!("Some({})", quote(text))
                )
            ));
        }
        out.push_str(&format!("{inner}],\n"));
        out.push_str(&format!("{inner}children: [\n"));
        for child in &self.children {
            child.write_plain(out, indent + 2);
            out.push_str(",\n");
        }
        out.push_str(&format!("{inner}],\n"));
        out.push_str(&format!("{inner}suggestions: ["));
        for (index, suggestion) in self.suggestions.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(&quote(suggestion));
        }
        out.push_str("],\n");
        out.push_str(&format!("{pad}}}"));
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.render().trim_end())
    }
}

impl From<ParseError> for Diagnostic {
    fn from(error: ParseError) -> Self {
        let message = error.to_string();
        let length = error.near.chars().count().max(1);
        let span = Span::new(error.position, error.position + length);
        let mut label = SpanLabel::primary(span);
        if !error.near.is_empty() {
            label = label.with_label(error.near);
        }
        Self {
            code: "42601".to_string(),
            level: DiagnosticLevel::Error,
            message,
            spans: vec![label],
            children: Vec::new(),
            suggestions: Vec::new(),
        }
    }
}

impl From<&ParseError> for Diagnostic {
    fn from(error: &ParseError) -> Self {
        Self::from(error.clone())
    }
}

fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}
