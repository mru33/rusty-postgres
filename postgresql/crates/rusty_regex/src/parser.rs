//! Recursive-descent parser for the supported regular expression syntax.

use crate::ast::{AssertKind, Ast, CharClass, PosixClass};
use crate::error::RegexError;
use crate::unicode::Property;

/// Maximum nesting depth of groups and bracket expressions.
const MAX_DEPTH: usize = 128;
/// Maximum number of capture groups.
const MAX_GROUPS: usize = 512;
/// Maximum repetition count accepted in a bound.
const MAX_REPEAT: u32 = 10_000;

/// The outcome of parsing a pattern.
pub(crate) struct Parsed {
    /// The parsed expression.
    pub(crate) ast: Ast,
    /// Number of capture groups, excluding group 0.
    pub(crate) groups: u32,
    /// Named groups, in declaration order.
    pub(crate) names: Vec<(String, u32)>,
}

/// Parse a pattern, optionally starting in case-insensitive mode.
pub(crate) fn parse(pattern: &str, case_insensitive: bool) -> Result<Parsed, RegexError> {
    let mut parser = Parser {
        chars: pattern.chars().collect(),
        pos: 0,
        groups: 0,
        names: Vec::new(),
        flags: Flags::new(case_insensitive),
        lookbehind: 0,
    };
    let ast = parser.parse_alt(0)?;
    if parser.pos < parser.chars.len() {
        return Err(parser.error("unmatched closing parenthesis"));
    }
    validate_backrefs(&ast, parser.groups)?;
    Ok(Parsed {
        ast,
        groups: parser.groups,
        names: parser.names,
    })
}

/// Check that every backreference points at an existing group.
fn validate_backrefs(ast: &Ast, groups: u32) -> Result<(), RegexError> {
    match ast {
        Ast::Backref(group) => {
            if *group == 0 || *group > groups {
                return Err(RegexError::InvalidBackreference(*group));
            }
        }
        Ast::Group { node, .. }
        | Ast::Repeat { node, .. }
        | Ast::Look { node, .. }
        | Ast::Atomic(node) => {
            validate_backrefs(node, groups)?;
        }
        Ast::Concat(items) | Ast::Alt(items) => {
            for item in items {
                validate_backrefs(item, groups)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parse-time option flags.
#[derive(Debug, Clone, Copy)]
struct Flags {
    case_insensitive: bool,
    /// Whether `.` and a negated bracket expression match newline.
    dot_matches_newline: bool,
    /// Whether `^` and `$` match at line boundaries.
    anchors_multiline: bool,
    expanded: bool,
    quoted: bool,
}

impl Flags {
    fn new(case_insensitive: bool) -> Self {
        Self {
            case_insensitive,
            dot_matches_newline: true,
            anchors_multiline: false,
            expanded: false,
            quoted: false,
        }
    }
}

/// One unit inside a bracket expression.
enum ClassUnit {
    /// A plain character, which may start or end a range.
    Char(char),
    /// A named class, property or other non-range member.
    Expr(CharClass),
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    groups: u32,
    names: Vec<(String, u32)>,
    flags: Flags,
    /// Nesting depth of lookbehind constraints. Groups inside them are not
    /// capture groups, matching PostgreSQL's numbering.
    lookbehind: u32,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    /// Returns `true` when the upcoming characters are exactly `text`.
    fn starts_with(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(offset, ch)| self.peek_at(offset) == Some(ch))
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn error(&self, message: impl Into<String>) -> RegexError {
        let char_position = self.pos + 1;
        let byte_position: usize = self.chars[..self.pos.min(self.chars.len())]
            .iter()
            .map(|c| c.len_utf8())
            .sum();
        RegexError::Parse(format!(
            "{} at character {} (byte {})",
            message.into(),
            char_position,
            byte_position
        ))
    }

    fn literal(&self, ch: char) -> Ast {
        Ast::Literal {
            ch,
            case_insensitive: self.flags.case_insensitive,
        }
    }

    /// Skip insignificant whitespace and comments in expanded mode.
    fn skip_expanded(&mut self) {
        if !self.flags.expanded {
            return;
        }
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => self.pos += 1,
                Some('#') => {
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_alt(&mut self, depth: usize) -> Result<Ast, RegexError> {
        if depth > MAX_DEPTH {
            return Err(RegexError::TooLarge);
        }
        let mut branches = vec![self.parse_concat(depth)?];
        while self.eat('|') {
            branches.push(self.parse_concat(depth)?);
        }
        if branches.len() == 1 {
            branches.pop().ok_or(RegexError::TooLarge)
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self, depth: usize) -> Result<Ast, RegexError> {
        let mut items = Vec::new();
        loop {
            if self.flags.quoted {
                let before = self.pos;
                let quoted = self.parse_quoted();
                items.push(quoted);
                if self.pos == before && self.flags.quoted {
                    break;
                }
                continue;
            }
            self.skip_expanded();
            match self.peek() {
                None | Some('|') | Some(')') => break,
                _ => items.push(self.parse_repeat(depth)?),
            }
        }
        match items.len() {
            0 => Ok(Ast::Empty),
            1 => items.pop().ok_or(RegexError::TooLarge),
            _ => Ok(Ast::Concat(items)),
        }
    }

    /// Consume literal text after `(?q)` until `\E` or the end of the
    /// enclosing group.
    fn parse_quoted(&mut self) -> Ast {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == ')' {
                break;
            }
            if c == '\\' && self.peek_at(1) == Some('E') {
                self.pos += 2;
                self.flags.quoted = false;
                break;
            }
            self.pos += 1;
            items.push(self.literal(c));
        }
        match items.len() {
            0 => Ast::Empty,
            1 => items.pop().unwrap_or(Ast::Empty),
            _ => Ast::Concat(items),
        }
    }

    fn parse_repeat(&mut self, depth: usize) -> Result<Ast, RegexError> {
        let atom = self.parse_atom(depth)?;
        self.skip_expanded();
        let Some((min, max)) = self.try_parse_bound()? else {
            return Ok(atom);
        };
        let greedy = !self.eat('?');
        let mut node = Ast::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        };
        if greedy && self.eat('+') {
            node = Ast::Atomic(Box::new(node));
        }
        if let Some(c) = self.peek() {
            let another = match c {
                '*' | '+' | '?' => true,
                '{' => self
                    .peek_at(1)
                    .is_some_and(|next| next.is_ascii_digit() || next == ','),
                _ => false,
            };
            if another {
                return Err(self.error("multiple repeat operators"));
            }
        }
        Ok(node)
    }

    fn try_parse_bound(&mut self) -> Result<Option<(u32, Option<u32>)>, RegexError> {
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                Ok(Some((0, None)))
            }
            Some('+') => {
                self.pos += 1;
                Ok(Some((1, None)))
            }
            Some('?') => {
                self.pos += 1;
                Ok(Some((0, Some(1))))
            }
            Some('{') => {
                let saved = self.pos;
                self.pos += 1;
                let Some(min) = self.parse_bound_number()? else {
                    self.pos = saved;
                    return Ok(None);
                };
                let max = if self.eat('}') {
                    Some(min)
                } else if self.eat(',') {
                    if self.eat('}') {
                        None
                    } else {
                        let Some(max) = self.parse_bound_number()? else {
                            self.pos = saved;
                            return Ok(None);
                        };
                        if !self.eat('}') {
                            self.pos = saved;
                            return Ok(None);
                        }
                        Some(max)
                    }
                } else {
                    self.pos = saved;
                    return Ok(None);
                };
                if let Some(max) = max
                    && min > max
                {
                    return Err(self.error("invalid repetition range"));
                }
                Ok(Some((min, max)))
            }
            _ => Ok(None),
        }
    }

    fn parse_bound_number(&mut self) -> Result<Option<u32>, RegexError> {
        let start = self.pos;
        let mut value: u64 = 0;
        while let Some(c) = self.peek() {
            let Some(digit) = c.to_digit(10) else {
                break;
            };
            value = value.saturating_mul(10).saturating_add(u64::from(digit));
            self.pos += 1;
        }
        if self.pos == start {
            return Ok(None);
        }
        if value > u64::from(MAX_REPEAT) {
            return Err(RegexError::TooLarge);
        }
        Ok(Some(value as u32))
    }

    fn parse_atom(&mut self, depth: usize) -> Result<Ast, RegexError> {
        let Some(c) = self.peek() else {
            return Err(self.error("unexpected end of pattern"));
        };
        match c {
            '(' => self.parse_group(depth),
            '[' => {
                // PostgreSQL's word-boundary character classes are zero-width
                // assertions rather than sets of characters.
                if self.starts_with("[[:<:]]") {
                    self.pos += 7;
                    return Ok(Ast::Assert(AssertKind::WordStart));
                }
                if self.starts_with("[[:>:]]") {
                    self.pos += 7;
                    return Ok(Ast::Assert(AssertKind::WordEnd));
                }
                self.parse_class(depth)
            }
            '.' => {
                self.pos += 1;
                Ok(Ast::Any {
                    match_newline: self.flags.dot_matches_newline,
                })
            }
            '^' => {
                self.pos += 1;
                Ok(Ast::Assert(if self.flags.anchors_multiline {
                    AssertKind::LineStart
                } else {
                    AssertKind::Start
                }))
            }
            '$' => {
                self.pos += 1;
                Ok(Ast::Assert(if self.flags.anchors_multiline {
                    AssertKind::LineEnd
                } else {
                    AssertKind::End
                }))
            }
            '\\' => {
                self.pos += 1;
                self.parse_escape()
            }
            '*' | '+' | '?' => Err(self.error("nothing to repeat")),
            ')' => Err(self.error("unmatched closing parenthesis")),
            _ => {
                self.pos += 1;
                Ok(self.literal(c))
            }
        }
    }

    fn parse_group(&mut self, depth: usize) -> Result<Ast, RegexError> {
        self.pos += 1;
        let saved = self.flags;
        let mut capture_index = None;
        if self.eat('?') {
            match self.peek() {
                Some(':') => {
                    self.pos += 1;
                }
                Some('#') => {
                    self.pos += 1;
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == ')' {
                            return Ok(Ast::Empty);
                        }
                    }
                    return Err(self.error("unterminated comment group"));
                }
                Some('<') => {
                    self.pos += 1;
                    if matches!(self.peek(), Some('=') | Some('!')) {
                        let positive = self.peek() == Some('=');
                        self.pos += 1;
                        self.lookbehind += 1;
                        let inner = self.parse_alt(depth + 1);
                        self.lookbehind -= 1;
                        let inner = inner?;
                        self.expect_close()?;
                        self.flags = saved;
                        return Ok(Ast::Look {
                            positive,
                            behind: true,
                            node: Box::new(inner),
                        });
                    }
                    let name = self.parse_group_name('>')?;
                    if self.lookbehind == 0 {
                        capture_index = Some(self.new_group(Some(name))?);
                    }
                }
                Some('P') => {
                    self.pos += 1;
                    if !self.eat('<') {
                        return Err(self.error("expected '<' after '(?P'"));
                    }
                    let name = self.parse_group_name('>')?;
                    if self.lookbehind == 0 {
                        capture_index = Some(self.new_group(Some(name))?);
                    }
                }
                Some('=') | Some('!') => {
                    let positive = self.peek() == Some('=');
                    self.pos += 1;
                    let inner = self.parse_alt(depth + 1)?;
                    self.expect_close()?;
                    self.flags = saved;
                    return Ok(Ast::Look {
                        positive,
                        behind: false,
                        node: Box::new(inner),
                    });
                }
                Some('>') => {
                    self.pos += 1;
                    let inner = self.parse_alt(depth + 1)?;
                    self.expect_close()?;
                    self.flags = saved;
                    return Ok(Ast::Atomic(Box::new(inner)));
                }
                Some('i' | 'c' | 'n' | 'm' | 'p' | 'w' | 's' | 'x' | 'q' | '-') => {
                    return self.parse_flag_group(depth, saved);
                }
                _ => return Err(self.error("unsupported group syntax")),
            }
        } else if self.lookbehind == 0 {
            capture_index = Some(self.new_group(None)?);
        }
        let inner = self.parse_alt(depth + 1)?;
        self.expect_close()?;
        self.flags = saved;
        Ok(Ast::Group {
            index: capture_index,
            node: Box::new(inner),
        })
    }

    fn parse_flag_group(&mut self, depth: usize, saved: Flags) -> Result<Ast, RegexError> {
        let mut flags = self.flags;
        loop {
            match self.peek() {
                Some('i') => {
                    flags.case_insensitive = true;
                    self.pos += 1;
                }
                Some('c') => {
                    flags.case_insensitive = false;
                    self.pos += 1;
                }
                Some('n') | Some('m') => {
                    flags.dot_matches_newline = false;
                    flags.anchors_multiline = true;
                    self.pos += 1;
                }
                Some('p') => {
                    flags.dot_matches_newline = false;
                    flags.anchors_multiline = false;
                    self.pos += 1;
                }
                Some('w') => {
                    flags.dot_matches_newline = true;
                    flags.anchors_multiline = true;
                    self.pos += 1;
                }
                Some('s') => {
                    flags.dot_matches_newline = true;
                    flags.anchors_multiline = false;
                    self.pos += 1;
                }
                Some('x') => {
                    flags.expanded = true;
                    self.pos += 1;
                }
                Some('q') => {
                    flags.quoted = true;
                    self.pos += 1;
                }
                Some('-') => {
                    self.pos += 1;
                    match self.peek() {
                        Some('i') => {
                            flags.case_insensitive = false;
                            self.pos += 1;
                        }
                        Some('n') | Some('m') => {
                            flags.dot_matches_newline = true;
                            flags.anchors_multiline = false;
                            self.pos += 1;
                        }
                        Some('p') => {
                            flags.dot_matches_newline = true;
                            self.pos += 1;
                        }
                        Some('w') => {
                            flags.anchors_multiline = false;
                            self.pos += 1;
                        }
                        Some('s') => {
                            flags.dot_matches_newline = false;
                            flags.anchors_multiline = true;
                            self.pos += 1;
                        }
                        Some('x') => {
                            flags.expanded = false;
                            self.pos += 1;
                        }
                        Some('q') => {
                            flags.quoted = false;
                            self.pos += 1;
                        }
                        _ => return Err(self.error("expected flag name after '-'")),
                    }
                }
                _ => break,
            }
        }
        self.flags = flags;
        if self.eat(')') {
            return Ok(Ast::Empty);
        }
        if !self.eat(':') {
            return Err(self.error("expected ':' or ')' after group flags"));
        }
        let inner = self.parse_alt(depth + 1)?;
        self.expect_close()?;
        self.flags = saved;
        Ok(Ast::Group {
            index: None,
            node: Box::new(inner),
        })
    }

    fn parse_group_name(&mut self, close: char) -> Result<String, RegexError> {
        let mut name = String::new();
        while let Some(c) = self.peek() {
            if c == close {
                self.pos += 1;
                if name.is_empty() {
                    return Err(self.error("empty group name"));
                }
                return Ok(name);
            }
            if !(c.is_alphanumeric() || c == '_') {
                return Err(self.error("invalid character in group name"));
            }
            name.push(c);
            self.pos += 1;
        }
        Err(self.error("unterminated group name"))
    }

    fn new_group(&mut self, name: Option<String>) -> Result<u32, RegexError> {
        if self.groups as usize >= MAX_GROUPS {
            return Err(RegexError::TooLarge);
        }
        self.groups += 1;
        let index = self.groups;
        if let Some(name) = name {
            if self.names.iter().any(|(existing, _)| *existing == name) {
                return Err(self.error(format!("duplicate group name '{name}'")));
            }
            self.names.push((name, index));
        }
        Ok(index)
    }

    fn expect_close(&mut self) -> Result<(), RegexError> {
        if self.eat(')') {
            Ok(())
        } else {
            Err(self.error("unmatched opening parenthesis"))
        }
    }

    fn parse_escape(&mut self) -> Result<Ast, RegexError> {
        let Some(c) = self.peek() else {
            return Err(self.error("trailing backslash"));
        };
        self.pos += 1;
        match c {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                let (class, negated) = match c {
                    'd' => (PosixClass::Digit, false),
                    'D' => (PosixClass::Digit, true),
                    'w' => (PosixClass::Word, false),
                    'W' => (PosixClass::Word, true),
                    's' => (PosixClass::Space, false),
                    _ => (PosixClass::Space, true),
                };
                Ok(Ast::Class {
                    class: CharClass::Posix { class, negated },
                    case_insensitive: false,
                })
            }
            'b' => Ok(Ast::Assert(AssertKind::WordBoundary)),
            'B' => Ok(Ast::Assert(AssertKind::NotWordBoundary)),
            'y' => Ok(Ast::Assert(AssertKind::WordBoundary)),
            'Y' => Ok(Ast::Assert(AssertKind::NotWordBoundary)),
            'm' => Ok(Ast::Assert(AssertKind::WordStart)),
            'M' => Ok(Ast::Assert(AssertKind::WordEnd)),
            'A' => Ok(Ast::Assert(AssertKind::Start)),
            'z' | 'Z' => Ok(Ast::Assert(AssertKind::End)),
            'E' => Ok(Ast::Empty),
            'X' => Ok(Ast::Grapheme),
            'R' => Ok(Ast::Alt(vec![
                Ast::Concat(vec![self.literal('\r'), self.literal('\n')]),
                Ast::Class {
                    class: CharClass::Union(vec![
                        CharClass::Range('\n', '\n'),
                        CharClass::Range('\u{b}', '\u{b}'),
                        CharClass::Range('\u{c}', '\u{c}'),
                        CharClass::Range('\r', '\r'),
                        CharClass::Range('\u{85}', '\u{85}'),
                        CharClass::Range('\u{2028}', '\u{2028}'),
                        CharClass::Range('\u{2029}', '\u{2029}'),
                    ]),
                    case_insensitive: false,
                },
            ])),
            'x' | 'u' | 'U' => {
                let ch = self.parse_hex_escape(c)?;
                Ok(self.literal(ch))
            }
            'c' => {
                let ch = self.parse_control_escape()?;
                Ok(self.literal(ch))
            }
            '0' => {
                let ch = self.parse_octal_escape(c);
                Ok(self.literal(ch))
            }
            '1'..='7' if self.peek().is_some_and(|next| ('0'..='7').contains(&next)) => {
                let ch = self.parse_octal_escape(c);
                Ok(self.literal(ch))
            }
            '1'..='9' => Ok(Ast::Backref(u32::from(c as u8 - b'0'))),
            'n' => Ok(self.literal('\n')),
            't' => Ok(self.literal('\t')),
            'r' => Ok(self.literal('\r')),
            'f' => Ok(self.literal('\u{c}')),
            'v' => Ok(self.literal('\u{b}')),
            'a' => Ok(self.literal('\u{7}')),
            'e' => Ok(self.literal('\u{1b}')),
            'p' | 'P' => {
                let class = self.parse_property()?;
                let class = if c == 'P' { negate_class(class) } else { class };
                Ok(Ast::Class {
                    class,
                    case_insensitive: false,
                })
            }
            _ if c.is_ascii_alphanumeric() => {
                Err(self.error(format!("invalid escape sequence '\\{c}'")))
            }
            _ => Ok(self.literal(c)),
        }
    }

    /// Parses the character after `\c`, producing its control-character
    /// form (`\cA` is U+0001), as PostgreSQL does.
    fn parse_control_escape(&mut self) -> Result<char, RegexError> {
        let Some(c) = self.peek() else {
            return Err(self.error("invalid escape \\ sequence"));
        };
        if !c.is_ascii() {
            return Err(self.error("invalid escape \\ sequence"));
        }
        self.pos += 1;
        let upper = c.to_ascii_uppercase() as u32;
        char::from_u32(upper & 0x1f).ok_or_else(|| self.error("invalid escape \\ sequence"))
    }

    /// Parses the hex digits after `\x`, `\u` or `\U`: `\x` takes one or two
    /// digits, `\u` exactly four and `\U` exactly eight.
    fn parse_hex_escape(&mut self, kind: char) -> Result<char, RegexError> {
        let (min, max) = match kind {
            'x' => (1, 2),
            'u' => (4, 4),
            _ => (8, 8),
        };
        let mut value: u32 = 0;
        let mut digits = 0;
        while digits < max {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(16)) else {
                break;
            };
            value = value.saturating_mul(16).saturating_add(digit);
            digits += 1;
            self.pos += 1;
        }
        if digits < min {
            return Err(self.error("invalid escape \\ sequence"));
        }
        if self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
            return Err(self.error("invalid escape \\ sequence"));
        }
        char::from_u32(value).ok_or_else(|| self.error("invalid escape \\ sequence"))
    }

    /// Parses up to two more octal digits after the first one already
    /// consumed. Values are truncated to a byte, as PostgreSQL does.
    fn parse_octal_escape(&mut self, first: char) -> char {
        let mut value = first.to_digit(8).unwrap_or(0);
        for _ in 0..2 {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(8)) else {
                break;
            };
            value = value.wrapping_mul(8).wrapping_add(digit);
            self.pos += 1;
        }
        char::from_u32(value & 0xFF).unwrap_or('\u{FFFD}')
    }

    fn parse_property(&mut self) -> Result<CharClass, RegexError> {
        if !self.eat('{') {
            return Err(self.error("expected '{' after Unicode property escape"));
        }
        let start = self.pos;
        let mut name = String::new();
        loop {
            match self.peek() {
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(c) => {
                    name.push(c);
                    self.pos += 1;
                }
                None => {
                    return Err(RegexError::Parse(format!(
                        "unterminated Unicode property starting at character {}",
                        start + 1
                    )));
                }
            }
        }
        let property = Property::from_name(&name)
            .ok_or_else(|| RegexError::Unsupported(format!("Unicode property '{name}'")))?;
        Ok(CharClass::Property {
            property,
            negated: false,
        })
    }

    fn parse_class(&mut self, depth: usize) -> Result<Ast, RegexError> {
        let class = self.parse_bracket(depth)?;
        Ok(Ast::Class {
            class,
            case_insensitive: self.flags.case_insensitive,
        })
    }

    fn parse_bracket(&mut self, depth: usize) -> Result<CharClass, RegexError> {
        if depth > MAX_DEPTH {
            return Err(RegexError::TooLarge);
        }
        self.pos += 1;
        let negated = self.eat('^');
        let mut leading = Vec::new();
        if self.peek() == Some(']') {
            self.pos += 1;
            leading.push(CharClass::Range(']', ']'));
        }
        let mut left = self.parse_bracket_term(depth)?;
        if !leading.is_empty() {
            leading.push(left);
            left = CharClass::Union(leading);
        }
        loop {
            if self.peek() == Some('&') && self.peek_at(1) == Some('&') {
                self.pos += 2;
                let right = self.parse_bracket_term(depth)?;
                left = CharClass::Intersection(Box::new(left), Box::new(right));
            } else if self.peek() == Some('-') && self.peek_at(1) == Some('-') {
                self.pos += 2;
                let right = self.parse_bracket_term(depth)?;
                left = CharClass::Difference(Box::new(left), Box::new(right));
            } else if self.peek() == Some('~') && self.peek_at(1) == Some('~') {
                self.pos += 2;
                let right = self.parse_bracket_term(depth)?;
                left = CharClass::SymmetricDifference(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        if !self.eat(']') {
            return Err(self.error("unterminated character class"));
        }
        let class = if negated {
            CharClass::Complement(Box::new(left))
        } else {
            left
        };
        if negated && !self.flags.dot_matches_newline {
            Ok(CharClass::Intersection(
                Box::new(class),
                Box::new(CharClass::Complement(Box::new(CharClass::Range(
                    '\n', '\n',
                )))),
            ))
        } else {
            Ok(class)
        }
    }

    /// Whether the next characters start a set operator with a right-hand
    /// operand.
    fn at_set_operator(&self) -> bool {
        matches!(self.peek(), Some('&') | Some('-') | Some('~'))
            && self.peek_at(1) == self.peek()
            && self.peek_at(2).is_some_and(|next| next != ']')
    }

    fn parse_bracket_term(&mut self, depth: usize) -> Result<CharClass, RegexError> {
        let mut items = Vec::new();
        loop {
            let unit = match self.peek() {
                None => return Err(self.error("unterminated character class")),
                Some(']') => break,
                Some('[') if self.peek_at(1) == Some(':') => {
                    ClassUnit::Expr(self.parse_posix_class()?)
                }
                Some('[') if self.peek_at(1) == Some('.') => {
                    ClassUnit::Char(self.parse_delimited_class('.', "collating element")?)
                }
                Some('[') if self.peek_at(1) == Some('=') => {
                    ClassUnit::Char(self.parse_delimited_class('=', "equivalence class")?)
                }
                Some('[') => ClassUnit::Expr(self.parse_bracket(depth + 1)?),
                _ if self.at_set_operator() => break,
                _ => self.parse_class_unit()?,
            };
            match unit {
                ClassUnit::Expr(expr) => items.push(expr),
                ClassUnit::Char(start) => {
                    let has_range = self.peek() == Some('-')
                        && self.peek_at(1).is_some()
                        && self.peek_at(1) != Some(']')
                        && self.peek_at(1) != Some('-')
                        && self.peek_at(1) != Some('[');
                    if has_range {
                        self.pos += 1;
                        match self.parse_class_unit()? {
                            ClassUnit::Char(end) => {
                                if end < start {
                                    return Err(self.error("invalid character class range"));
                                }
                                items.push(CharClass::Range(start, end));
                            }
                            ClassUnit::Expr(expr) => {
                                items.push(CharClass::Range(start, start));
                                items.push(CharClass::Range('-', '-'));
                                items.push(expr);
                            }
                        }
                    } else {
                        items.push(CharClass::Range(start, start));
                    }
                }
            }
        }
        Ok(CharClass::Union(items))
    }

    /// Parse a `[.name.]` collating element or `[=name=]` equivalence class
    /// inside a bracket expression. Only single-character elements exist in
    /// the C locale.
    fn parse_delimited_class(&mut self, delimiter: char, what: &str) -> Result<char, RegexError> {
        self.pos += 2;
        let start = self.pos;
        loop {
            match self.peek() {
                None => return Err(self.error(format!("unterminated {what}"))),
                Some(c) if c == delimiter && self.peek_at(1) == Some(']') => break,
                Some(_) => self.pos += 1,
            }
        }
        let element: String = self.chars[start..self.pos].iter().collect();
        self.pos += 2;
        let mut chars = element.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) => Ok(ch),
            _ => Err(self.error(format!("invalid {what}"))),
        }
    }

    fn parse_posix_class(&mut self) -> Result<CharClass, RegexError> {
        self.pos += 2;
        let negated = self.eat('^');
        let mut name = String::new();
        loop {
            match self.peek() {
                Some(':') if self.peek_at(1) == Some(']') => {
                    self.pos += 2;
                    break;
                }
                Some(c) => {
                    name.push(c);
                    self.pos += 1;
                }
                None => return Err(self.error("unterminated POSIX character class")),
            }
        }
        let class = PosixClass::from_name(&name)
            .ok_or_else(|| self.error(format!("unknown POSIX character class '[:{name}:]'")))?;
        Ok(CharClass::Posix { class, negated })
    }

    fn parse_class_unit(&mut self) -> Result<ClassUnit, RegexError> {
        match self.peek() {
            Some('\\') => {
                self.pos += 1;
                self.parse_class_escape()
            }
            Some(c) => {
                self.pos += 1;
                Ok(ClassUnit::Char(c))
            }
            None => Err(self.error("unterminated character class")),
        }
    }

    fn parse_class_escape(&mut self) -> Result<ClassUnit, RegexError> {
        let Some(c) = self.peek() else {
            return Err(self.error("trailing backslash"));
        };
        self.pos += 1;
        let posix = |class, negated| ClassUnit::Expr(CharClass::Posix { class, negated });
        match c {
            'd' => Ok(posix(PosixClass::Digit, false)),
            'D' => Ok(posix(PosixClass::Digit, true)),
            'w' => Ok(posix(PosixClass::Word, false)),
            'W' => Ok(posix(PosixClass::Word, true)),
            's' => Ok(posix(PosixClass::Space, false)),
            'S' => Ok(posix(PosixClass::Space, true)),
            'p' | 'P' => {
                let class = self.parse_property()?;
                Ok(ClassUnit::Expr(if c == 'P' {
                    negate_class(class)
                } else {
                    class
                }))
            }
            'b' => Ok(ClassUnit::Char('\u{8}')),
            'n' => Ok(ClassUnit::Char('\n')),
            't' => Ok(ClassUnit::Char('\t')),
            'r' => Ok(ClassUnit::Char('\r')),
            'f' => Ok(ClassUnit::Char('\u{c}')),
            'v' => Ok(ClassUnit::Char('\u{b}')),
            'a' => Ok(ClassUnit::Char('\u{7}')),
            'e' => Ok(ClassUnit::Char('\u{1b}')),
            'x' | 'u' | 'U' => Ok(ClassUnit::Char(self.parse_hex_escape(c)?)),
            'c' => Ok(ClassUnit::Char(self.parse_control_escape()?)),
            '0'..='7' => Ok(ClassUnit::Char(self.parse_octal_escape(c))),
            '8' | '9' => Err(self.error("backreferences are not allowed inside character classes")),
            _ if c.is_ascii_alphanumeric() => {
                Err(self.error(format!("invalid escape sequence '\\{c}'")))
            }
            _ => Ok(ClassUnit::Char(c)),
        }
    }
}

/// Complement a class, keeping property negation on the leaf when possible.
fn negate_class(class: CharClass) -> CharClass {
    match class {
        CharClass::Property { property, negated } => CharClass::Property {
            property,
            negated: !negated,
        },
        other => CharClass::Complement(Box::new(other)),
    }
}
