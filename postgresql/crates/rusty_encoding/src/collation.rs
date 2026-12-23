//! Collations and the registry that resolves their names.
//!
//! Comparisons operate on code points or on case-folded forms. No Unicode
//! normalization is applied, so canonically equivalent strings that differ in
//! composition (for example a precomposed `é` and `e` plus a combining acute
//! accent) are not treated as equal.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use rusty_sys::{Locale, LocaleCategory, strcoll_l, strxfrm_l};

use crate::case::case_fold;
use crate::encoding::EncodingError;
use crate::normalization::{NormalizationForm, normalize};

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

    /// Returns a locale-dependent binary key for hash indexes and hash joins.
    ///
    /// Strings that compare equal under this collation produce the same key.
    /// The key is only meaningful within the same collation: different locales
    /// may assign different keys to the same string, so keys must not be
    /// persisted or compared across collations.
    fn collation_key(&self, text: &str) -> Vec<u8> {
        self.sort_key(text)
            .unwrap_or_else(|| text.as_bytes().to_vec())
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

/// A case-insensitive collation using full Unicode case folding.
///
/// Unlike [`CaseInsensitive`], which folds ASCII only, this maps multi-character
/// folds such as `ß` to `ss`, so `Straße` and `STRASSE` compare equal.
#[derive(Clone, Copy, Debug, Default)]
pub struct FullCaseInsensitive;

impl Collation for FullCaseInsensitive {
    fn name(&self) -> &str {
        "unicode_ci"
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        case_fold(a).cmp(&case_fold(b))
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        Some(case_fold(text).into_bytes())
    }
}

/// A collation backed by a named platform locale.
///
/// The [`rusty_sys::Locale`] handle for the collation category is created once
/// on first use and cached for the lifetime of the collation. Comparison uses
/// `strcoll_l` and sort keys use `strxfrm_l`.
///
/// When the named locale is not installed, the handle cannot be created and
/// comparison falls back to Unicode code point order. This keeps collations
/// usable on minimal systems that only provide the `C` locale; the fallback is
/// exact for `C` and `POSIX`.
pub struct LibcCollation {
    locale: String,
    handle: OnceLock<Option<Locale>>,
}

impl LibcCollation {
    /// Creates a collation for the named locale.
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: locale.into(),
            handle: OnceLock::new(),
        }
    }

    /// Returns the locale name.
    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// Returns the cached locale handle, creating it on first use.
    ///
    /// Returns `None` when the locale is not installed on this system.
    pub fn locale_handle(&self) -> Option<&Locale> {
        self.handle
            .get_or_init(|| Locale::new(LocaleCategory::Collate, &self.locale).ok())
            .as_ref()
    }
}

impl fmt::Debug for LibcCollation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibcCollation")
            .field("locale", &self.locale)
            .field("resolved", &self.handle.get().is_some_and(Option::is_some))
            .finish()
    }
}

impl PartialEq for LibcCollation {
    fn eq(&self, other: &Self) -> bool {
        self.locale == other.locale
    }
}

impl Eq for LibcCollation {}

impl Collation for LibcCollation {
    fn name(&self) -> &str {
        &self.locale
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        match self.locale_handle() {
            Some(locale) => {
                strcoll_l(a, b, locale).unwrap_or_else(|_| DefaultCollation.compare(a, b))
            }
            None => DefaultCollation.compare(a, b),
        }
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        match self.locale_handle() {
            Some(locale) => Some(
                strxfrm_l(text, locale)
                    .unwrap_or_else(|_| DefaultCollation.sort_key(text).unwrap_or_default()),
            ),
            None => DefaultCollation.sort_key(text),
        }
    }
}

/// A collation wrapper that normalizes both operands before delegating.
///
/// PostgreSQL does not normalize text implicitly; wrapping a collation in
/// `Normalized` is an explicit opt-in to canonical or compatibility
/// equivalence.
pub struct Normalized<C> {
    inner: C,
    form: NormalizationForm,
}

impl<C> Normalized<C> {
    /// Wraps `inner`, normalizing operands to `form` first.
    pub fn new(inner: C, form: NormalizationForm) -> Self {
        Self { inner, form }
    }

    /// Returns the wrapped collation.
    pub fn inner(&self) -> &C {
        &self.inner
    }

    /// Returns the normalization form applied before comparison.
    pub fn form(&self) -> NormalizationForm {
        self.form
    }
}

impl<C: Collation> Collation for Normalized<C> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        self.inner
            .compare(&normalize(a, self.form), &normalize(b, self.form))
    }

    fn sort_key(&self, text: &str) -> Option<Vec<u8>> {
        self.inner.sort_key(&normalize(text, self.form))
    }

    fn eq(&self, a: &str, b: &str) -> bool {
        a == b
            || self
                .inner
                .eq(&normalize(a, self.form), &normalize(b, self.form))
    }
}

/// A collection of collations addressable by name.
///
/// Names are matched case-insensitively. No other normalization is applied, so
/// locale modifiers and suffixes such as `.UTF-8` remain distinct from the base
/// name (`C` and `C.UTF-8` are different entries).
///
/// A fresh registry contains `C`, `POSIX`, `default` (also `ucs_basic` and
/// `unicode`), `C.UTF-8` (also `C.utf8`), `en_US.UTF-8` (also `en_US.utf8`),
/// `case_insensitive` (also `ci`), `unicode_ci` (also `casefold` and
/// `full_case_insensitive`) and `case_insensitive_nfc`.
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
        registry.register(Box::new(FullCaseInsensitive));
        registry.register(Box::new(LibcCollation::new("C.UTF-8")));
        registry.register(Box::new(LibcCollation::new("en_US.UTF-8")));
        registry.register_alias("ucs_basic", Box::new(DefaultCollation));
        registry.register_alias("unicode", Box::new(DefaultCollation));
        registry.register_alias("ci", Box::new(CaseInsensitive));
        registry.register_alias("casefold", Box::new(FullCaseInsensitive));
        registry.register_alias("full_case_insensitive", Box::new(FullCaseInsensitive));
        registry.register_alias("C.utf8", Box::new(LibcCollation::new("C.UTF-8")));
        registry.register_alias("en_US.utf8", Box::new(LibcCollation::new("en_US.UTF-8")));
        registry.register_alias(
            "ci_nfc",
            Box::new(Normalized::new(CaseInsensitive, NormalizationForm::Nfc)),
        );
        registry.register_alias(
            "case_insensitive_nfc",
            Box::new(Normalized::new(CaseInsensitive, NormalizationForm::Nfc)),
        );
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
            &FullCaseInsensitive,
            &LibcCollation::new("C"),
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
        let error = registry.resolve("fr_FR.UTF-8").err().unwrap();
        assert_eq!(
            error,
            EncodingError::UnknownCollation("fr_FR.UTF-8".to_string())
        );
    }

    #[test]
    fn full_case_insensitive_folds_unicode() {
        assert!(FullCaseInsensitive.eq("Straße", "STRASSE"));
        assert!(FullCaseInsensitive.eq("ΣΟΦΟΣ", "σοφος"));
        assert!(FullCaseInsensitive.eq("ﬁle", "FILE"));
        assert!(FullCaseInsensitive.eq("maße", "masse"));
        assert!(!FullCaseInsensitive.eq("maske", "masse"));
    }

    #[test]
    fn libc_collation_uses_locale_name_and_c_locale() {
        let collation = LibcCollation::new("C");
        assert_eq!(collation.name(), "C");
        assert_eq!(collation.locale(), "C");
        assert!(collation.locale_handle().is_some());
        assert_eq!(collation.compare("A", "a"), Ordering::Less);
        assert_eq!(collation.compare("a", "a"), Ordering::Equal);
        assert_eq!(collation.compare("é", "中"), Ordering::Less);
        assert_eq!(
            collation
                .sort_key("a")
                .unwrap()
                .cmp(&collation.sort_key("b").unwrap()),
            collation.compare("a", "b")
        );
    }

    #[test]
    fn strcoll_matches_strxfrm_for_c() {
        assert_strcoll_matches_strxfrm(&LibcCollation::new("C"));
    }

    #[test]
    fn strcoll_matches_strxfrm_for_en_us() {
        let collation = LibcCollation::new("en_US.UTF-8");
        if collation.locale_handle().is_none() {
            return;
        }
        assert_strcoll_matches_strxfrm(&collation);
    }

    fn assert_strcoll_matches_strxfrm(collation: &LibcCollation) {
        let samples = [
            "apple", "Apple", "banana", "Ápple", "éclair", "zebra", "Zebra", "", "a", "á",
        ];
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

    #[test]
    fn c_and_en_us_order_accents_and_case_differently() {
        let c = LibcCollation::new("C");
        let en = LibcCollation::new("en_US.UTF-8");
        if en.locale_handle().is_none() {
            return;
        }
        let words = ["apple", "Banana", "Ápple", "banana"];
        let mut c_sorted = words;
        let mut en_sorted = words;
        c_sorted.sort_by(|a, b| c.compare(a, b));
        en_sorted.sort_by(|a, b| en.compare(a, b));
        assert_ne!(c_sorted, en_sorted);
    }

    #[test]
    fn locale_handle_is_cached() {
        let collation = LibcCollation::new("C");
        let first = collation.locale_handle().unwrap();
        let second = collation.locale_handle().unwrap();
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn missing_locale_falls_back_to_code_points() {
        let collation = LibcCollation::new("zz_ZZ.UTF-8");
        assert!(collation.locale_handle().is_none());
        assert_eq!(collation.compare("b", "a"), Ordering::Greater);
        assert_eq!(collation.compare("é", "中"), Ordering::Less);
        assert_eq!(collation.sort_key("a"), DefaultCollation.sort_key("a"));
        assert_eq!(
            collation.collation_key("é"),
            DefaultCollation.collation_key("é")
        );
    }

    #[test]
    fn case_insensitive_wrapper_is_registered() {
        let registry = CollationRegistry::new();
        let collation = registry.resolve("ci_nfc").unwrap();
        assert!(collation.eq("ABC", "abc"));
        assert!(!collation.eq("é", "É"));
        assert_eq!(
            registry.resolve("case_insensitive_nfc").unwrap().name(),
            "case_insensitive"
        );
    }

    #[test]
    fn registry_locale_names_are_case_insensitive_but_distinct() {
        let registry = CollationRegistry::new();
        assert_eq!(registry.resolve("c.utf-8").unwrap().name(), "C.UTF-8");
        assert_eq!(registry.resolve("C.utf8").unwrap().name(), "C.UTF-8");
        assert_eq!(registry.resolve("C").unwrap().name(), "C");
        assert_ne!(
            registry.resolve("C").unwrap().name(),
            registry.resolve("C.UTF-8").unwrap().name()
        );
        assert_eq!(
            registry.resolve("EN_US.UTF-8").unwrap().name(),
            "en_US.UTF-8"
        );
    }

    #[test]
    fn collation_key_is_stable() {
        let collation = LibcCollation::new("C");
        assert_eq!(
            collation.collation_key("hello"),
            collation.collation_key("hello")
        );
        assert_ne!(
            collation.collation_key("hello"),
            collation.collation_key("world")
        );
    }

    #[test]
    fn collation_key_agrees_for_collation_equal_strings() {
        assert_eq!(
            FullCaseInsensitive.collation_key("Straße"),
            FullCaseInsensitive.collation_key("STRASSE")
        );
        assert_eq!(
            CaseInsensitive.collation_key("Hello"),
            CaseInsensitive.collation_key("hELLo")
        );
        let normalized = Normalized::new(LibcCollation::new("C"), NormalizationForm::Nfc);
        assert!(normalized.eq("é", "e\u{301}"));
        assert_eq!(
            normalized.collation_key("é"),
            normalized.collation_key("e\u{301}")
        );
    }

    #[test]
    fn posix_and_c_locale_agree() {
        let c = LibcCollation::new("C");
        let posix = LibcCollation::new("POSIX");
        for a in ["", "a", "A", "é", "中", "z"] {
            for b in ["", "a", "A", "é", "中", "z"] {
                assert_eq!(c.compare(a, b), posix.compare(a, b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn c_utf8_locale_is_usable() {
        let registry = CollationRegistry::new();
        let collation = registry.resolve("C.UTF-8").unwrap();
        assert_eq!(collation.compare("a", "b"), Ordering::Less);
        assert_eq!(collation.compare("b", "a"), Ordering::Greater);
        let key_a = collation.sort_key("a").unwrap();
        let key_b = collation.sort_key("b").unwrap();
        assert_eq!(key_a.cmp(&key_b), collation.compare("a", "b"));
    }

    #[test]
    fn libc_collation_equality_uses_locale_name() {
        assert_eq!(LibcCollation::new("C"), LibcCollation::new("C"));
        assert_ne!(LibcCollation::new("C"), LibcCollation::new("C.UTF-8"));
        assert!(format!("{:?}", LibcCollation::new("C")).contains("C"));
    }

    #[test]
    fn registry_includes_locale_collations() {
        let registry = CollationRegistry::new();
        assert_eq!(
            registry.resolve("en_US.UTF-8").unwrap().name(),
            "en_US.UTF-8"
        );
        assert_eq!(
            registry.resolve("EN_us.utf8").unwrap().name(),
            "en_US.UTF-8"
        );
        assert_eq!(registry.resolve("casefold").unwrap().name(), "unicode_ci");
    }

    #[test]
    fn registry_accepts_custom_collations() {
        let mut registry = CollationRegistry::new();
        registry.register_alias("reverse", Box::new(DefaultCollation));
        assert_eq!(registry.resolve("reverse").unwrap().name(), "default");
        assert!(registry.names().any(|name| name == "case_insensitive"));
    }
}
