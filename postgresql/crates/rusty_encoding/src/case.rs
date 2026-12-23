//! Case conversion, case folding and locale-specific case mappings.
//!
//! The mappings are Unicode simple and special-case mappings applied per
//! character, with context-sensitive handling for the Greek final sigma and
//! for the Turkish and Lithuanian dotted-i rules. No Unicode normalization is
//! performed.

use crate::case_tables::{CASE_FOLD_EXCEPTIONS, TITLECASE_EXCEPTIONS};
use crate::normalization::{NormalizationForm, normalize};

/// Locale-specific case-mapping rules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaseLocale {
    /// Default Unicode (root) rules.
    #[default]
    Root,
    /// Turkish rules for the dotted and dotless i.
    Turkish,
    /// Lithuanian rules for i and j followed by an accent.
    Lithuanian,
}

/// Returns `text` mapped to lower case with root rules.
pub fn lower(text: &str) -> String {
    lower_in(text, CaseLocale::Root)
}

/// Returns `text` mapped to lower case under `locale`'s rules.
///
/// In every locale a Greek capital sigma at the end of a word becomes the
/// final form `ς`.
pub fn lower_in(text: &str, locale: CaseLocale) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        match locale {
            CaseLocale::Turkish => match character {
                'I' => {
                    out.push('ı');
                    index += 1;
                    continue;
                }
                'İ' => {
                    out.push('i');
                    index += 1;
                    continue;
                }
                _ => {}
            },
            CaseLocale::Lithuanian => {
                let precomposed = match character {
                    'Ì' => Some("i\u{307}\u{300}"),
                    'Í' => Some("i\u{307}\u{301}"),
                    'Ĩ' => Some("i\u{307}\u{303}"),
                    _ => None,
                };
                if let Some(replacement) = precomposed {
                    out.push_str(replacement);
                    index += 1;
                    continue;
                }
                if matches!(character, 'I' | 'J' | 'Į') {
                    out.extend(character.to_lowercase());
                    if matches!(
                        chars.get(index + 1),
                        Some('\u{300}' | '\u{301}' | '\u{303}')
                    ) {
                        out.push('\u{307}');
                    }
                    index += 1;
                    continue;
                }
            }
            CaseLocale::Root => {}
        }

        if character == 'Σ' {
            let before = chars[..index]
                .iter()
                .rev()
                .copied()
                .find(|c| !is_case_ignorable(*c));
            let after = chars[index + 1..]
                .iter()
                .copied()
                .find(|c| !is_case_ignorable(*c));
            let is_final = before.is_some_and(is_cased) && !after.is_some_and(is_cased);
            out.push(if is_final { 'ς' } else { 'σ' });
        } else {
            out.extend(character.to_lowercase());
        }
        index += 1;
    }
    out
}

/// Returns `text` mapped to upper case with root rules.
pub fn upper(text: &str) -> String {
    upper_in(text, CaseLocale::Root)
}

/// Returns `text` mapped to upper case under `locale`'s rules.
pub fn upper_in(text: &str, locale: CaseLocale) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, &character) in chars.iter().enumerate() {
        match locale {
            CaseLocale::Turkish => match character {
                'i' => {
                    out.push('İ');
                    continue;
                }
                'ı' => {
                    out.push('I');
                    continue;
                }
                _ => {}
            },
            CaseLocale::Lithuanian => {
                if character == '\u{307}' && index > 0 && matches!(chars[index - 1], 'i' | 'j') {
                    continue;
                }
            }
            CaseLocale::Root => {}
        }
        out.extend(character.to_uppercase());
    }
    out
}

/// Returns `text` with the first character of every word title-cased and the
/// remaining characters lower-cased.
///
/// A word is a run of alphanumeric characters; every other character is left
/// unchanged and separates words.
pub fn initcap(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at_word_start = true;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if at_word_start {
                push_titlecase(&mut out, character);
            } else {
                out.extend(character.to_lowercase());
            }
            at_word_start = false;
        } else {
            out.push(character);
            at_word_start = true;
        }
    }
    out
}

/// Returns the full Unicode case folding of `text`.
///
/// Case folding is the comparison form of case: unlike lower-casing it maps
/// both members of a case pair to the same string, including multi-character
/// folds such as `ß` to `ss` and `ﬃ` to `ffi`.
pub fn case_fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        push_case_fold(&mut out, character);
    }
    out
}

/// Returns whether `a` and `b` are equal under full Unicode case folding.
pub fn case_fold_eq(a: &str, b: &str) -> bool {
    case_fold(a) == case_fold(b)
}

/// Returns the full case folding of `text`, normalized to `form`.
///
/// Folding can produce sequences that are not in a normalization form, so
/// callers comparing folded strings across different source spellings can ask
/// for NFC or NFKC here. This is opt-in: PostgreSQL does not normalize
/// implicitly.
pub fn case_fold_normalized(text: &str, form: NormalizationForm) -> String {
    normalize(&case_fold(text), form)
}

fn push_case_fold(out: &mut String, character: char) {
    match CASE_FOLD_EXCEPTIONS.binary_search_by_key(&character, |&(key, _)| key) {
        Ok(index) => out.push_str(CASE_FOLD_EXCEPTIONS[index].1),
        Err(_) => out.extend(character.to_lowercase()),
    }
}

fn push_titlecase(out: &mut String, character: char) {
    match TITLECASE_EXCEPTIONS.binary_search_by_key(&character, |&(key, _)| key) {
        Ok(index) => out.push_str(TITLECASE_EXCEPTIONS[index].1),
        Err(_) => out.extend(character.to_uppercase()),
    }
}

fn is_cased(character: char) -> bool {
    character.is_lowercase() || character.is_uppercase() || character.is_alphabetic()
}

fn is_case_ignorable(character: char) -> bool {
    if character.is_whitespace() || character.is_alphanumeric() {
        return false;
    }
    if character.is_ascii() {
        return matches!(character, '\'' | '"' | '.' | ':' | '`' | '^');
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_and_upper_ascii() {
        assert_eq!(lower("HeLLo WoRLD"), "hello world");
        assert_eq!(upper("HeLLo WoRLD"), "HELLO WORLD");
        assert_eq!(lower(""), "");
        assert_eq!(upper(""), "");
    }

    #[test]
    fn lower_and_upper_unicode() {
        assert_eq!(lower("CAFÉ"), "café");
        assert_eq!(upper("café"), "CAFÉ");
        assert_eq!(lower("ΣΟΦΟΣ"), "σοφος");
        assert_eq!(upper("straße"), "STRASSE");
        assert_eq!(lower("中"), "中");
    }

    #[test]
    fn final_sigma_depends_on_context() {
        assert_eq!(lower("ΟΣ"), "ος");
        assert_eq!(lower("ΟΣΑ"), "οσα");
        assert_eq!(lower("ΟΣ'"), "ος'");
        assert_eq!(lower("ΟΣ Α"), "ος α");
        assert_eq!(lower("ΑΣ'Α"), "ασ'α");
        assert_eq!(lower("Σ"), "σ");
    }

    #[test]
    fn turkish_dotted_i() {
        assert_eq!(lower_in("ISTANBUL", CaseLocale::Turkish), "ıstanbul");
        assert_eq!(lower_in("İSTANBUL", CaseLocale::Turkish), "istanbul");
        assert_eq!(upper_in("istanbul", CaseLocale::Turkish), "İSTANBUL");
        assert_eq!(upper_in("ırmak", CaseLocale::Turkish), "IRMAK");
        assert_eq!(lower_in("ISTANBUL", CaseLocale::Root), "istanbul");
    }

    #[test]
    fn lithuanian_dotted_i() {
        assert_eq!(
            lower_in("I\u{301}", CaseLocale::Lithuanian),
            "i\u{307}\u{301}"
        );
        assert_eq!(
            lower_in("J\u{300}", CaseLocale::Lithuanian),
            "j\u{307}\u{300}"
        );
        assert_eq!(lower_in("Í", CaseLocale::Lithuanian), "i\u{307}\u{301}");
        assert_eq!(lower_in("I", CaseLocale::Lithuanian), "i");
        assert_eq!(upper_in("i\u{307}", CaseLocale::Lithuanian), "I");
        assert_eq!(upper_in("j\u{307}", CaseLocale::Lithuanian), "J");
        assert_eq!(upper_in("i\u{307}", CaseLocale::Root), "I\u{307}");
    }

    #[test]
    fn full_case_folding_handles_multi_character_folds() {
        assert_eq!(case_fold("ß"), "ss");
        assert_eq!(case_fold("ẞ"), "ss");
        assert_eq!(case_fold("ﬃ"), "ffi");
        assert_eq!(case_fold("ς"), "σ");
        assert_eq!(case_fold("µ"), "μ");
        assert_eq!(case_fold("Straße"), "strasse");
    }

    #[test]
    fn full_case_fold_comparison() {
        assert!(case_fold_eq("Straße", "STRASSE"));
        assert!(case_fold_eq("ΣΟΦΟΣ", "σοφος"));
        assert!(case_fold_eq("ﬁle", "FILE"));
        assert!(case_fold_eq("maße", "masse"));
        assert!(!case_fold_eq("maske", "masse"));
    }

    #[test]
    fn comparison_does_not_normalize() {
        assert_ne!(case_fold("é"), case_fold("e\u{301}"));
        assert!(!case_fold_eq("é", "e\u{301}"));
        assert!(case_fold_eq("é", "É"));
    }

    #[test]
    fn initcap_capitalises_words() {
        assert_eq!(initcap("hello world"), "Hello World");
        assert_eq!(initcap("HELLO wORLD"), "Hello World");
        assert_eq!(initcap("  multiple   spaces  "), "  Multiple   Spaces  ");
        assert_eq!(initcap("foo-bar_baz"), "Foo-Bar_Baz");
        assert_eq!(initcap(""), "");
    }

    #[test]
    fn initcap_handles_unicode_and_digits() {
        assert_eq!(initcap("éclair au chocolat"), "Éclair Au Chocolat");
        assert_eq!(initcap("abc123def"), "Abc123def");
        assert_eq!(initcap("中文字"), "中文字");
    }

    #[test]
    fn initcap_uses_titlecase_for_digraphs() {
        assert_eq!(initcap("ǆuro"), "ǅuro");
        assert_eq!(initcap("ǉubav"), "ǈubav");
        assert_eq!(initcap("ßeta"), "Sseta");
    }
}
