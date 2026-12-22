//! Collations and the registry that resolves their names.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::encoding::EncodingError;

/// A total ordering over strings, together with an optional binary sort key.
///
/// Implementations must be consistent: `compare` returning
/// [`Ordering::Equal`] must agree with [`Collation::eq`], and a sort key, when
/// provided, must order strings exactly like `compare`.
pub trait Collation {
    /// Returns the name of the collation.
    fn name(&self) -> &str;

    /// Compares `a` and `b`.
    fn compare(&self, a: &str, b: &str) -> Ordering;

    /// Returns a binary key whose bytewise order matches [`Collation::compare`],
    /// or `None` when the collation cannot produce one.
    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        let _ = text;
        None
    }

    /// Returns whether `a` and `b` are equal under this collation.
    fn eq(&self, a: &str, b: &str) -> bool {
        self.compare(a, b) == Ordering::Equal
    }
}

/// The `C` collation: bytewise comparison of the UTF-8 representation.
#[derive(Clone, Copy, Debug, Default)]
pub struct C;

impl Collation for C {
    fn name(&self) -> &str {
        "C"
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        a.as_bytes().cmp(b.as_bytes())
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        Some(text.as_bytes().to_vec())
    }
}

/// The `POSIX` collation.
///
/// On the supported target the POSIX locale uses the same bytewise ordering as
/// `C`, so this is an alias for that behaviour.
#[derive(Clone, Copy, Debug, Default)]
pub struct Posix;

impl Collation for Posix {
    fn name(&self) -> &str {
        "POSIX"
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        C.compare(a, b)
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        C.sort_key(text)
    }
}

/// The default collation: Unicode code point order.
///
/// Note that UTF-8 is order-preserving, so on valid UTF-8 input this orders
/// strings the same way the `C` collation does; the two differ only in intent
/// and in how they would treat arbitrary bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCollation;

impl Collation for DefaultCollation {
    fn name(&self) -> &str {
        "default"
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        let mut left = a.chars();
        let mut right = b.chars();
        loop {
            match (left.next(), right.next()) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) => match x.cmp(&y) {
                    Ordering::Equal => {}
                    other => return other,
                },
            }
        }
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        Some(
            text.chars()
                .flat_map(|character| (character as u32).to_be_bytes())
                .collect(),
        )
    }
}

/// A case-insensitive collation that folds ASCII letters only.
///
/// This is the equality used by `ILIKE` for ASCII text. Non-ASCII characters
/// are compared exactly; use [`crate::lower`] before comparing when full
/// Unicode case mapping is required.
#[derive(Clone, Copy, Debug, Default)]
pub struct CaseInsensitive;

fn fold_ascii(byte: u8) -> u8 {
    if byte.is_ascii_uppercase() {
        byte.to_ascii_lowercase()
    } else {
        byte
    }
}

impl Collation for CaseInsensitive {
    fn name(&self) -> &str {
        "case_insensitive"
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        a.bytes().map(fold_ascii).cmp(b.bytes().map(fold_ascii))
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        Some(text.bytes().map(fold_ascii).collect())
    }
}

/// A collection of collations addressable by name.
///
/// Names are matched case-insensitively. A fresh registry contains `C`,
/// `POSIX`, `default` (also `ucs_basic` and `unicode`) and
/// `case_insensitive` (also `ci`).
#[derive(Default)]
pub struct CollationRegistry {
    collations: BTreeMap<String, Box<dyn Collation>>,
}

impl CollationRegistry {
    /// Creates a registry containing the built-in collations.
    pub fn new() -> Self {
        let mut registry = Self::default();
        registry.register(Box::new(C));
        registry.register(Box::new(Posix));
        registry.register(Box::new(DefaultCollation));
        registry.register(Box::new(CaseInsensitive));
        registry.register_alias("ucs_basic", Box::new(DefaultCollation));
        registry.register_alias("unicode", Box::new(DefaultCollation));
        registry.register_alias("ci", Box::new(CaseInsensitive));
        registry
    }

    /// Registers a collation under its own name, replacing any existing one.
    pub fn register(&mut self, collation: Box<dyn Collation>) {
        let name = collation.name().to_ascii_lowercase();
        self.collations.insert(name, collation);
    }

    /// Registers a collation under an additional alias.
    pub fn register_alias(&mut self, alias: &str, collation: Box<dyn Collation>) {
        self.collations
            .insert(alias.to_ascii_lowercase(), collation);
    }

    /// Resolves a collation name, returning an error for unknown names.
    pub fn resolve(&self, name: &str) -> Result<&dyn Collation, EncodingError> {
        self.collations
            .get(&name.to_ascii_lowercase())
            .map(|collation| collation.as_ref())
            .ok_or_else(|| EncodingError::UnknownCollation(name.to_string()))
    }

    /// Iterates over the canonical names of the registered collations.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.collations.values().map(|collation| collation.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_and_posix_agree() {
        let samples = ["", "a", "A", "ab", "b", "é", "中", "😀"];
        for a in samples {
            for b in samples {
                assert_eq!(C.compare(a, b), Posix.compare(a, b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn default_collation_uses_code_points() {
        assert_eq!(DefaultCollation.compare("A", "a"), Ordering::Less);
        assert_eq!(DefaultCollation.compare("a", "b"), Ordering::Less);
        assert_eq!(DefaultCollation.compare("é", "中"), Ordering::Less);
        assert_eq!(DefaultCollation.compare("😀", "中"), Ordering::Greater);
        assert_eq!(DefaultCollation.compare("same", "same"), Ordering::Equal);
        assert_eq!(DefaultCollation.compare("abc", "ab"), Ordering::Greater);
    }

    #[test]
    fn c_and_default_order_the_same_samples() {
        let mut c_order = vec!["z", "A", "é", "中", "a", "😀"];
        let mut default_order = c_order.clone();
        c_order.sort_by(|a, b| C.compare(a, b));
        default_order.sort_by(|a, b| DefaultCollation.compare(a, b));
        assert_eq!(c_order, default_order);
        assert_eq!(c_order, vec!["A", "a", "z", "é", "中", "😀"]);
    }

    #[test]
    fn case_insensitive_folds_ascii() {
        assert_eq!(CaseInsensitive.compare("HeLLo", "hello"), Ordering::Equal);
        assert!(CaseInsensitive.eq("ABC", "abc"));
        assert!(!CaseInsensitive.eq("Ä", "ä"));
        assert_eq!(CaseInsensitive.compare("abc", "ABD"), Ordering::Less);
    }

    #[test]
    fn sort_keys_match_compare() {
        let samples = ["", "a", "A", "ab", "b", "é", "中", "😀", "zz"];
        for collation in [
            &C as &dyn Collation,
            &Posix,
            &DefaultCollation,
            &CaseInsensitive,
        ] {
            for a in samples {
                for b in samples {
                    let key_a = collation.sort_key(a).unwrap();
                    let key_b = collation.sort_key(b).unwrap();
                    assert_eq!(
                        key_a.cmp(&key_b),
                        collation.compare(a, b),
                        "{}: {a:?} vs {b:?}",
                        collation.name()
                    );
                }
            }
        }
    }

    #[test]
    fn registry_resolves_builtins() {
        let registry = CollationRegistry::new();
        assert_eq!(registry.resolve("C").unwrap().name(), "C");
        assert_eq!(registry.resolve("posix").unwrap().name(), "POSIX");
        assert_eq!(registry.resolve("DEFAULT").unwrap().name(), "default");
        assert_eq!(registry.resolve("ucs_basic").unwrap().name(), "default");
        assert_eq!(registry.resolve("CI").unwrap().name(), "case_insensitive");
    }

    #[test]
    fn registry_reports_unknown_collations() {
        let registry = CollationRegistry::new();
        let error = registry.resolve("en_US.UTF-8").err().unwrap();
        assert_eq!(
            error,
            EncodingError::UnknownCollation("en_US.UTF-8".to_string())
        );
    }

    #[test]
    fn registry_accepts_custom_collations() {
        let mut registry = CollationRegistry::new();
        registry.register_alias("reverse", Box::new(DefaultCollation));
        assert_eq!(registry.resolve("reverse").unwrap().name(), "default");
        assert!(registry.names().any(|name| name == "case_insensitive"));
    }
}
