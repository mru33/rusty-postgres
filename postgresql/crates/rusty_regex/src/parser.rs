//! Recursive-descent parser for the supported regular expression syntax.

use crate::ast::{Ast, CharClass, ClassItem, PosixClass};
use crate::error::RegexError;

/// Maximum nesting depth of groups and classes.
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
        case_insensitive,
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
        Ast::Group { node, .. } | Ast::Repeat { node, .. } => {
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

/// One unit inside a bracket expression.
enum ClassUnit {
    /// A plain character, which may start or end a range.
    Char(char),
    /// A named class or other non-range member.
    Item(ClassItem),
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    groups: u32,
    names: Vec<(String, u32)>,
    case_insensitive: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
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
            case_insensitive: self.case_insensitive,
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
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            items.push(self.parse_repeat(depth)?);
        }
        match items.len() {
            0 => Ok(Ast::Empty),
            1 => items.pop().ok_or(RegexError::TooLarge),
            _ => Ok(Ast::Concat(items)),
        }
    }

    fn parse_repeat(&mut self, depth: usize) -> Result<Ast, RegexError> {
        let atom = self.parse_atom(depth)?;
        let Some((min, max)) = self.try_parse_bound()? else {
            return Ok(atom);
        };
        let greedy = !self.eat('?');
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
        Ok(Ast::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        })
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
            '[' => self.parse_class(),
            '.' => {
                self.pos += 1;
                Ok(Ast::Any)
            }
            '^' => {
                self.pos += 1;
                Ok(Ast::Start)
            }
            '$' => {
                self.pos += 1;
                Ok(Ast::End)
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
        let saved_ci = self.case_insensitive;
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
                Some('i') | Some('-') => {
                    let mut ci = self.case_insensitive;
                    loop {
                        match self.peek() {
                            Some('i') => {
                                ci = true;
                                self.pos += 1;
                            }
                            Some('-') => {
                                self.pos += 1;
                                if self.eat('i') {
                                    ci = false;
                                } else {
                                    return Err(self.error("expected flag name after '-'"));
                                }
                            }
                            _ => break,
                        }
                    }
                    self.case_insensitive = ci;
                    if self.eat(')') {
                        return Ok(Ast::Empty);
                    }
                    if !self.eat(':') {
                        return Err(self.error("expected ':' or ')' after group flags"));
                    }
                    let inner = self.parse_alt(depth + 1)?;
                    self.expect_close()?;
                    self.case_insensitive = saved_ci;
                    return Ok(Ast::Group {
                        index: None,
                        node: Box::new(inner),
                    });
                }
                Some('<') => {
                    self.pos += 1;
                    if matches!(self.peek(), Some('=') | Some('!')) {
                        return Err(RegexError::Unsupported("lookbehind assertions".to_string()));
                    }
                    let name = self.parse_group_name('>')?;
                    capture_index = Some(self.new_group(Some(name))?);
                }
                Some('P') => {
                    self.pos += 1;
                    if !self.eat('<') {
                        return Err(self.error("expected '<' after '(?P'"));
                    }
                    let name = self.parse_group_name('>')?;
                    capture_index = Some(self.new_group(Some(name))?);
                }
                Some('=') | Some('!') => {
                    return Err(RegexError::Unsupported("lookahead assertions".to_string()));
                }
                _ => return Err(self.error("unsupported group syntax")),
            }
        } else {
            capture_index = Some(self.new_group(None)?);
        }
        let inner = self.parse_alt(depth + 1)?;
        self.expect_close()?;
        self.case_insensitive = saved_ci;
        Ok(Ast::Group {
            index: capture_index,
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
                    class: CharClass {
                        negated: false,
                        items: vec![ClassItem::Posix { class, negated }],
                    },
                    case_insensitive: false,
                })
            }
            'b' => Ok(Ast::WordBoundary(true)),
            'B' => Ok(Ast::WordBoundary(false)),
            'A' => Ok(Ast::Start),
            'z' | 'Z' => Ok(Ast::End),
            '1'..='9' => Ok(Ast::Backref(u32::from(c as u8 - b'0'))),
            'n' => Ok(self.literal('\n')),
            't' => Ok(self.literal('\t')),
            'r' => Ok(self.literal('\r')),
            'f' => Ok(self.literal('\u{c}')),
            'v' => Ok(self.literal('\u{b}')),
            'a' => Ok(self.literal('\u{7}')),
            'e' => Ok(self.literal('\u{1b}')),
            'p' | 'P' => Err(RegexError::Unsupported(
                "Unicode property escapes".to_string(),
            )),
            _ if c.is_ascii_alphanumeric() => {
                Err(self.error(format!("invalid escape sequence '\\{c}'")))
            }
            _ => Ok(self.literal(c)),
        }
    }

    fn parse_class(&mut self) -> Result<Ast, RegexError> {
        self.pos += 1;
        let negated = self.eat('^');
        let mut items = Vec::new();
        let mut first = true;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated character class")),
                Some(']') => {
                    self.pos += 1;
                    if first {
                        items.push(ClassItem::Range(']', ']'));
                        first = false;
                        continue;
                    }
                    break;
                }
                Some('[') if self.peek_at(1) == Some(':') => {
                    self.pos += 2;
                    let class_negated = self.eat('^');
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
                            None => {
                                return Err(self.error("unterminated POSIX character class"));
                            }
                        }
                    }
                    let class = PosixClass::from_name(&name).ok_or_else(|| {
                        self.error(format!("unknown POSIX character class '[:{name}:]'"))
                    })?;
                    items.push(ClassItem::Posix {
                        class,
                        negated: class_negated,
                    });
                    first = false;
                    continue;
                }
                _ => {}
            }
            let unit = self.parse_class_unit()?;
            match unit {
                ClassUnit::Item(item) => items.push(item),
                ClassUnit::Char(start) => {
                    let has_range = self.peek() == Some('-')
                        && self.peek_at(1).is_some()
                        && self.peek_at(1) != Some(']');
                    if has_range {
                        self.pos += 1;
                        match self.parse_class_unit()? {
                            ClassUnit::Char(end) => {
                                if end < start {
                                    return Err(self.error("invalid character class range"));
                                }
                                items.push(ClassItem::Range(start, end));
                            }
                            ClassUnit::Item(item) => {
                                items.push(ClassItem::Range(start, start));
                                items.push(ClassItem::Range('-', '-'));
                                items.push(item);
                            }
                        }
                    } else {
                        items.push(ClassItem::Range(start, start));
                    }
                }
            }
            first = false;
        }
        Ok(Ast::Class {
            class: CharClass { negated, items },
            case_insensitive: self.case_insensitive,
        })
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
        match c {
            'd' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Digit,
                negated: false,
            })),
            'D' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Digit,
                negated: true,
            })),
            'w' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Word,
                negated: false,
            })),
            'W' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Word,
                negated: true,
            })),
            's' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Space,
                negated: false,
            })),
            'S' => Ok(ClassUnit::Item(ClassItem::Posix {
                class: PosixClass::Space,
                negated: true,
            })),
            'b' => Ok(ClassUnit::Char('\u{8}')),
            'n' => Ok(ClassUnit::Char('\n')),
            't' => Ok(ClassUnit::Char('\t')),
            'r' => Ok(ClassUnit::Char('\r')),
            'f' => Ok(ClassUnit::Char('\u{c}')),
            'v' => Ok(ClassUnit::Char('\u{b}')),
            'a' => Ok(ClassUnit::Char('\u{7}')),
            'e' => Ok(ClassUnit::Char('\u{1b}')),
            'p' | 'P' => Err(RegexError::Unsupported(
                "Unicode property escapes".to_string(),
            )),
            '1'..='9' => Err(self.error("backreferences are not allowed inside character classes")),
            _ if c.is_ascii_alphanumeric() => {
                Err(self.error(format!("invalid escape sequence '\\{c}'")))
            }
            _ => Ok(ClassUnit::Char(c)),
        }
    }
}
