//! Unicode property names and lookup over the generated tables.

use crate::ast::PosixClass;
use crate::unicode_data::{
    BLOCK_RANGES, BLOCKS, GENERAL_CATEGORIES, GENERAL_CATEGORY_RANGES, SCRIPT_RANGES, SCRIPTS,
};

/// A Unicode property usable inside `\p{...}`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Property {
    /// One exact general category, stored as an index into
    /// `GENERAL_CATEGORIES`.
    Category(u8),
    /// A general-category group such as `L`, stored as its leading byte.
    CategoryGroup(u8),
    /// One script, stored as an index into `SCRIPTS`.
    Script(u16),
    /// One block, stored as an index into `BLOCKS`.
    Block(u16),
    /// A POSIX-style class that has a `char` predicate.
    Posix(PosixClass),
}

impl Property {
    /// Resolve a property name or `key=value` form.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        let name = name.trim();
        if let Some((key, value)) = name.split_once('=') {
            let key = normalize(key);
            if key == "script" || key == "sc" {
                return script_id(value).map(Self::Script);
            }
            if key == "generalcategory" || key == "gc" {
                return category(value);
            }
            if key == "block" || key == "blk" {
                return block_id(value).map(Self::Block);
            }
            return None;
        }
        if let Some(category) = category(name) {
            return Some(category);
        }
        if let Some(rest) = name.strip_prefix("In")
            && let Some(id) = block_id(rest)
        {
            return Some(Self::Block(id));
        }
        if let Some(id) = script_id(name) {
            return Some(Self::Script(id));
        }
        posix(name).map(Self::Posix)
    }

    /// Test a character against the property.
    pub(crate) fn matches(self, c: char) -> bool {
        match self {
            Self::Category(id) => general_category(c) == id,
            Self::CategoryGroup(group) => {
                GENERAL_CATEGORIES[general_category(c) as usize].as_bytes()[0] == group
            }
            Self::Script(id) => script_of(c) == Some(id),
            Self::Block(id) => block_of(c) == Some(id),
            Self::Posix(class) => class.matches(c),
        }
    }
}

/// Fold a property name to lowercase without separators.
fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Resolve a general category or category group.
fn category(name: &str) -> Option<Property> {
    let normalized = normalize(name);
    if let Some(id) = category_id(&normalized) {
        return Some(Property::Category(id));
    }
    let group = match normalized.as_str() {
        "l" | "letter" => b'L',
        "m" | "mark" => b'M',
        "n" | "number" => b'N',
        "p" | "punctuation" => b'P',
        "s" | "symbol" => b'S',
        "z" | "separator" => b'Z',
        "c" | "other" => b'C',
        _ => return None,
    };
    Some(Property::CategoryGroup(group))
}

/// Map a normalized name to an exact general category.
fn category_id(normalized: &str) -> Option<u8> {
    let short = match normalized {
        "uppercaseletter" => "Lu",
        "lowercaseletter" => "Ll",
        "titlecaseletter" => "Lt",
        "modifierletter" => "Lm",
        "otherletter" => "Lo",
        "nonspacingmark" => "Mn",
        "spacingmark" => "Mc",
        "enclosingmark" => "Me",
        "decimalnumber" => "Nd",
        "letternumber" => "Nl",
        "othernumber" => "No",
        "connectorpunctuation" => "Pc",
        "dashpunctuation" => "Pd",
        "openpunctuation" => "Ps",
        "closepunctuation" => "Pe",
        "initialpunctuation" => "Pi",
        "finalpunctuation" => "Pf",
        "otherpunctuation" => "Po",
        "mathsymbol" => "Sm",
        "currencysymbol" => "Sc",
        "modifiersymbol" => "Sk",
        "othersymbol" => "So",
        "spaceseparator" => "Zs",
        "lineseparator" => "Zl",
        "paragraphseparator" => "Zp",
        "control" => "Cc",
        "format" => "Cf",
        "surrogate" => "Cs",
        "privateuse" => "Co",
        "unassigned" => "Cn",
        other if other.len() == 2 => {
            let mut chars = other.chars();
            let first = chars.next()?.to_ascii_uppercase();
            let second = chars.next()?.to_ascii_lowercase();
            return GENERAL_CATEGORIES
                .iter()
                .position(|name| {
                    let bytes = name.as_bytes();
                    bytes[0] == first as u8 && bytes[1] == second as u8
                })
                .map(|index| index as u8);
        }
        _ => return None,
    };
    GENERAL_CATEGORIES
        .iter()
        .position(|name| *name == short)
        .map(|index| index as u8)
}

/// Resolve a script name.
fn script_id(name: &str) -> Option<u16> {
    let normalized = normalize(name);
    SCRIPTS
        .iter()
        .position(|script| normalize(script) == normalized)
        .map(|index| index as u16)
}

/// Resolve a block name.
fn block_id(name: &str) -> Option<u16> {
    let normalized = normalize(name);
    BLOCKS
        .iter()
        .position(|block| normalize(block) == normalized)
        .map(|index| index as u16)
}

/// Resolve POSIX-style property names.
fn posix(name: &str) -> Option<PosixClass> {
    let normalized = normalize(name);
    Some(match normalized.as_str() {
        "alpha" | "alphabetic" => PosixClass::Alpha,
        "digit" => PosixClass::Digit,
        "alnum" => PosixClass::Alnum,
        "space" | "whitespace" => PosixClass::Space,
        "upper" | "uppercase" => PosixClass::Upper,
        "lower" | "lowercase" => PosixClass::Lower,
        "punct" | "punctuation" => PosixClass::Punct,
        "graph" => PosixClass::Graph,
        "print" => PosixClass::Print,
        "cntrl" | "control" => PosixClass::Cntrl,
        "xdigit" | "hexdigit" => PosixClass::Xdigit,
        "word" => PosixClass::Word,
        "blank" => PosixClass::Blank,
        _ => return None,
    })
}

/// Binary-search a sorted range table.
fn lookup(table: &[(u32, u32, u16)], code: u32) -> Option<u16> {
    let index = table.partition_point(|&(start, _, _)| start <= code);
    if index == 0 {
        return None;
    }
    let (_, end, value) = table[index - 1];
    if code <= end { Some(value) } else { None }
}

/// General category of a character as an index into `GENERAL_CATEGORIES`.
pub(crate) fn general_category(c: char) -> u8 {
    lookup(GENERAL_CATEGORY_RANGES, c as u32)
        .map(|id| id as u8)
        .unwrap_or_else(|| {
            GENERAL_CATEGORIES
                .iter()
                .position(|name| *name == "Cn")
                .unwrap_or(0) as u8
        })
}

/// Whether a character is a combining mark (`M*` general categories).
pub(crate) fn is_mark(c: char) -> bool {
    GENERAL_CATEGORIES[general_category(c) as usize].starts_with('M')
}

/// Whether a character is a control character (`Cc`).
pub(crate) fn is_control(c: char) -> bool {
    GENERAL_CATEGORIES[general_category(c) as usize] == "Cc"
}

/// Script of a character as an index into `SCRIPTS`, when covered.
pub(crate) fn script_of(c: char) -> Option<u16> {
    lookup(SCRIPT_RANGES, c as u32)
}

/// Block of a character as an index into `BLOCKS`, when covered.
pub(crate) fn block_of(c: char) -> Option<u16> {
    lookup(BLOCK_RANGES, c as u32)
}
