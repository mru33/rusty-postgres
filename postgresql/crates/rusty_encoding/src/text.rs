//! Text matching and fuzzy-search helpers.
//!
//! This module provides accent removal, phonetic codes, edit distances and
//! trigram similarity, all operating on Unicode scalar values rather than
//! bytes. The trigram functions follow `pg_trgm`: words are padded with two
//! spaces on the left and one on the right, each word is lower-cased, and
//! trigrams are character windows. Unlike `pg_trgm`, multibyte trigrams are
//! kept as readable strings instead of being compacted into hashed three-byte
//! values.

use std::cmp::min;
use std::collections::{BTreeMap, BTreeSet};

use crate::case::lower;
use crate::encoding::{Encoding, EncodingError, convert_from_utf8};
use crate::normalization::{NormalizationForm, combining_class, normalize};

/// Characters that canonical decomposition does not reduce to ASCII.
///
/// Sorted by code point for binary search. They are applied before NFD, so
/// letters such as `ø` and `ł` that have no decomposition still lose their
/// diacritic or ligature form.
const UNACCENT_EXCEPTIONS: &[(char, &str)] = &[
    ('\u{00C6}', "AE"),
    ('\u{00D0}', "D"),
    ('\u{00D8}', "O"),
    ('\u{00DE}', "TH"),
    ('\u{00DF}', "ss"),
    ('\u{00E6}', "ae"),
    ('\u{00F0}', "d"),
    ('\u{00F8}', "o"),
    ('\u{0110}', "D"),
    ('\u{0111}', "d"),
    ('\u{0126}', "H"),
    ('\u{0127}', "h"),
    ('\u{0131}', "i"),
    ('\u{0141}', "L"),
    ('\u{0142}', "l"),
    ('\u{014A}', "N"),
    ('\u{014B}', "n"),
    ('\u{0152}', "OE"),
    ('\u{0153}', "oe"),
    ('\u{0166}', "T"),
    ('\u{0167}', "t"),
    ('\u{017F}', "s"),
    ('\u{018F}', "E"),
    ('\u{0192}', "f"),
    ('\u{01DD}', "e"),
    ('\u{1E9E}', "SS"),
];

/// Removes accents and diacritics from `text`.
///
/// The text is decomposed with NFD, combining marks are dropped, and the
/// result is recomposed with NFC. Characters that NFD does not reduce are
/// handled by a small exception table: for example `ß` becomes `ss`, `ø`
/// becomes `o`, `ł` becomes `l` and `æ` becomes `ae`.
pub fn unaccent(text: &str) -> String {
    let mut mapped = String::with_capacity(text.len());
    for character in text.chars() {
        match UNACCENT_EXCEPTIONS.binary_search_by_key(&character, |&(key, _)| key) {
            Ok(index) => mapped.push_str(UNACCENT_EXCEPTIONS[index].1),
            Err(_) => mapped.push(character),
        }
    }
    let decomposed = normalize(&mapped, NormalizationForm::Nfd);
    let without_marks: String = decomposed
        .chars()
        .filter(|&character| combining_class(character) == 0)
        .collect();
    normalize(&without_marks, NormalizationForm::Nfc)
}

fn soundex_code(character: char) -> u8 {
    match character.to_ascii_uppercase() {
        'B' | 'F' | 'P' | 'V' => 1,
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => 2,
        'D' | 'T' => 3,
        'L' => 4,
        'M' | 'N' => 5,
        'R' => 6,
        _ => 0,
    }
}

fn is_ignored_letter(character: char) -> bool {
    matches!(character.to_ascii_uppercase(), 'H' | 'W')
}

/// Returns the four-character Soundex code of `text`.
///
/// The first letter is kept and upper-cased. Following letters map to digits,
/// adjacent equal digits are collapsed, vowels reset the previous digit, and
/// `H`/`W` are ignored without resetting. The code is padded with `0`. Text
/// without any letter yields `0000`.
pub fn soundex(text: &str) -> String {
    let mut characters = text.chars();
    let Some(first) = characters.find(|character| character.is_alphabetic()) else {
        return "0000".to_string();
    };

    let mut out = String::with_capacity(4);
    out.push(first.to_uppercase().next().unwrap_or(first));
    let mut last_code = soundex_code(first);

    for character in characters {
        if !character.is_alphabetic() {
            continue;
        }
        let code = soundex_code(character);
        if code == 0 {
            if !is_ignored_letter(character) {
                last_code = 0;
            }
            continue;
        }
        if code != last_code {
            out.push(char::from(b'0' + code));
            last_code = code;
            if out.len() == 4 {
                break;
            }
        }
    }

    while out.len() < 4 {
        out.push('0');
    }
    out
}

/// Returns how many of the four Soundex positions of `a` and `b` match.
pub fn difference(a: &str, b: &str) -> usize {
    soundex(a)
        .chars()
        .zip(soundex(b).chars())
        .filter(|(left, right)| left == right)
        .count()
}

/// Returns the Levenshtein distance between `a` and `b`.
///
/// Insertions, deletions and substitutions each cost one.
pub fn levenshtein(a: &str, b: &str) -> usize {
    levenshtein_with_costs(a, b, 1, 1, 1)
}

/// Returns the edit distance using insertions and deletions only.
///
/// A substitution is therefore equivalent to a deletion followed by an
/// insertion, costing two.
pub fn levenshtein_ins_del(a: &str, b: &str) -> usize {
    levenshtein_with_costs(a, b, 1, 1, 2)
}

/// Returns the weighted edit distance between `a` and `b`.
///
/// `insert_cost` is the cost of inserting a character of `b`, `delete_cost`
/// the cost of deleting a character of `a`, and `substitute_cost` the cost of
/// replacing one character. The dynamic program keeps only one row, so it uses
/// `O(min(a, b))` memory.
pub fn levenshtein_with_costs(
    a: &str,
    b: &str,
    insert_cost: usize,
    delete_cost: usize,
    substitute_cost: usize,
) -> usize {
    let (long, short, insert_cost, delete_cost) = if a.chars().count() >= b.chars().count() {
        (a, b, insert_cost, delete_cost)
    } else {
        (b, a, delete_cost, insert_cost)
    };
    let short: Vec<char> = short.chars().collect();

    let mut previous: Vec<usize> = (0..=short.len())
        .map(|index| index.saturating_mul(insert_cost))
        .collect();

    for (row, long_character) in long.chars().enumerate() {
        let mut current = vec![0_usize; short.len() + 1];
        current[0] = (row + 1).saturating_mul(delete_cost);
        for (column, &short_character) in short.iter().enumerate() {
            let substitution =
                previous[column].saturating_add(if long_character == short_character {
                    0
                } else {
                    substitute_cost
                });
            let deletion = previous[column + 1].saturating_add(delete_cost);
            let insertion = current[column].saturating_add(insert_cost);
            current[column + 1] = min(min(deletion, insertion), substitution);
        }
        previous = current;
    }

    previous[short.len()]
}

/// Returns the Damerau-Levenshtein distance with adjacent transpositions.
///
/// This is the optimal string alignment variant: each substring is edited at
/// most once. It keeps three rows, so it uses `O(min(a, b))` memory.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let (long, short) = if a.chars().count() >= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    let short: Vec<char> = short.chars().collect();
    let width = short.len();

    let mut previous_previous = vec![0_usize; width + 1];
    let mut previous: Vec<usize> = (0..=width).collect();
    let mut previous_long: Option<char> = None;

    for (row, long_character) in long.chars().enumerate() {
        let row = row + 1;
        let mut current = vec![0_usize; width + 1];
        current[0] = row;
        for (column, &short_character) in short.iter().enumerate() {
            let column = column + 1;
            let substitution =
                previous[column - 1] + usize::from(long_character != short_character);
            let deletion = previous[column] + 1;
            let insertion = current[column - 1] + 1;
            let mut best = min(min(deletion, insertion), substitution);
            if row > 1
                && column > 1
                && long_character == short[column - 2]
                && previous_long == Some(short[column - 1])
            {
                best = min(best, previous_previous[column - 2] + 1);
            }
            current[column] = best;
        }
        previous_previous = std::mem::replace(&mut previous, current);
        previous_long = Some(long_character);
    }

    previous[width]
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn push_word_trigrams(word: &str, out: &mut Vec<String>) {
    let lowered = lower(word);
    let mut padded = String::with_capacity(lowered.len() + 3);
    padded.push_str("  ");
    padded.push_str(&lowered);
    padded.push(' ');
    let characters: Vec<char> = padded.chars().collect();
    for window in characters.windows(3) {
        out.push(window.iter().collect());
    }
}

fn trigrams_with_duplicates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    for character in text.chars() {
        if is_word_character(character) {
            word.push(character);
        } else if !word.is_empty() {
            push_word_trigrams(&word, &mut out);
            word.clear();
        }
    }
    if !word.is_empty() {
        push_word_trigrams(&word, &mut out);
    }
    out
}

fn trigram_set(text: &str) -> BTreeSet<String> {
    trigrams_with_duplicates(text).into_iter().collect()
}

/// Returns the sorted set of trigrams of `text`.
///
/// Each word is padded like `pg_trgm` pads it (two spaces before, one after)
/// and lower-cased. The result is the `text[]` that `show_trgm` returns, with
/// readable strings in place of hashed multibyte trigrams.
pub fn show_trgm(text: &str) -> Vec<String> {
    trigram_set(text).into_iter().collect()
}

/// Returns the trigram Jaccard similarity of `a` and `b`, in `0.0..=1.0`.
///
/// This is `pg_trgm`'s `similarity`: the number of common unique trigrams
/// divided by the size of their union. Two empty trigram sets score `0.0`.
pub fn similarity(a: &str, b: &str) -> f32 {
    let left = trigram_set(a);
    let right = trigram_set(b);
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let common = left.intersection(&right).count();
    common as f32 / (left.len() + right.len() - common) as f32
}

/// Returns the greatest trigram similarity of `a` to any continuous extent of `b`.
///
/// This is `pg_trgm`'s `word_similarity`. The extent is a contiguous run of
/// trigrams of `b`; for each one the Jaccard similarity with the trigram set
/// of `a` is computed and the maximum is returned. The implementation checks
/// every extent, which is `O(n^2 log n)` in the number of trigrams of `b`.
pub fn word_similarity(a: &str, b: &str) -> f32 {
    let pattern = trigram_set(a);
    if pattern.is_empty() {
        return 0.0;
    }
    let text = trigrams_with_duplicates(b);
    if text.is_empty() {
        return 0.0;
    }

    let mut best = 0.0_f32;
    for start in 0..text.len() {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut unique_text = 0_usize;
        let mut common = 0_usize;
        for trigram in &text[start..] {
            let count = counts.entry(trigram.as_str()).or_insert(0);
            if *count == 0 {
                unique_text += 1;
                if pattern.contains(trigram.as_str()) {
                    common += 1;
                }
            }
            *count += 1;

            if common > 0 {
                let score = common as f32 / (pattern.len() + unique_text - common) as f32;
                if score > best {
                    best = score;
                    if best == 1.0 {
                        return best;
                    }
                }
            }
        }
    }
    best
}

/// Converts `text` to ASCII using the transliteration rules of `encoding`.
///
/// The text must be representable in `encoding`; otherwise
/// [`EncodingError::Unrepresentable`] is returned. Accents are removed and
/// characters without an ASCII approximation become `?`. `SQL_ASCII` and
/// `UTF8` transliterate without a repertoire check, and `ASCII` requires the
/// text to be ASCII already. Unsupported multibyte encodings return
/// [`EncodingError::UnsupportedEncoding`].
pub fn to_ascii(text: &str, encoding: Encoding) -> Result<String, EncodingError> {
    match encoding {
        Encoding::Unsupported(name) => Err(EncodingError::UnsupportedEncoding(name.to_string())),
        Encoding::Ascii => match text.chars().find(|character| !character.is_ascii()) {
            Some(character) => Err(EncodingError::Unrepresentable { character }),
            None => Ok(text.to_string()),
        },
        Encoding::Utf8 | Encoding::SqlAscii => Ok(ascii_approximation(text)),
        _ => {
            convert_from_utf8(text, encoding)?;
            Ok(ascii_approximation(text))
        }
    }
}

fn ascii_approximation(text: &str) -> String {
    unaccent(text)
        .chars()
        .map(|character| if character.is_ascii() { character } else { '?' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaccent_removes_combining_marks() {
        assert_eq!(unaccent("Hôtel Crème Brûlée"), "Hotel Creme Brulee");
        assert_eq!(unaccent("ÀÉÎÕÜ"), "AEIOU");
        assert_eq!(unaccent("café"), "cafe");
        assert_eq!(unaccent(""), "");
        assert_eq!(unaccent("plain"), "plain");
    }

    #[test]
    fn unaccent_applies_exceptions() {
        assert_eq!(unaccent("straße"), "strasse");
        assert_eq!(unaccent("Ærøskøbing"), "AEroskobing");
        assert_eq!(unaccent("Łódź"), "Lodz");
        assert_eq!(unaccent("Œuvre"), "OEuvre");
        assert_eq!(unaccent("Þingvellir"), "THingvellir");
        assert_eq!(unaccent("đại"), "dai");
    }

    #[test]
    fn soundex_known_values() {
        for (input, expected) in [
            ("Robert", "R163"),
            ("Rupert", "R163"),
            ("Rubin", "R150"),
            ("Ashcraft", "A261"),
            ("Ashcroft", "A261"),
            ("Tymczak", "T522"),
            ("Pfister", "P236"),
            ("Honeyman", "H555"),
            ("Anne", "A500"),
            ("Lee", "L000"),
        ] {
            assert_eq!(soundex(input), expected, "{input}");
        }
        assert_eq!(soundex(""), "0000");
        assert_eq!(soundex("123"), "0000");
    }

    #[test]
    fn soundex_ignores_h_and_w_without_resetting() {
        assert_eq!(soundex("Ashcraft"), soundex("Ascraft"));
        assert_eq!(soundex("Honeyman"), "H555");
    }

    #[test]
    fn difference_counts_matching_positions() {
        assert_eq!(difference("Robert", "Rupert"), 4);
        assert_eq!(difference("Robert", "Rubin"), 2);
        assert_eq!(difference("Anne", "Ann"), 4);
        assert_eq!(difference("Lee", "Lee"), 4);
        assert_eq!(difference("Lee", "Bob"), 2);
    }

    #[test]
    fn levenshtein_handles_empty_and_ascii() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", ""), 3);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("flaw", "lawn"), 2);
        assert_eq!(levenshtein("same", "same"), 0);
    }

    #[test]
    fn levenshtein_counts_characters_not_bytes() {
        assert_eq!(levenshtein("é", "e"), 1);
        assert_eq!(levenshtein("中文", "中"), 1);
        assert_eq!(levenshtein("😀a", "😀b"), 1);
        assert_eq!(levenshtein("a中", "a文"), 1);
    }

    #[test]
    fn levenshtein_ins_del_has_no_cheap_substitution() {
        assert_eq!(levenshtein_ins_del("abc", "abd"), 2);
        assert_eq!(levenshtein_ins_del("abc", "abc"), 0);
        assert_eq!(levenshtein_ins_del("", "abc"), 3);
        assert_eq!(levenshtein_ins_del("kitten", "sitting"), 5);
    }

    #[test]
    fn levenshtein_with_costs_respects_weights() {
        assert_eq!(levenshtein_with_costs("abc", "abd", 1, 1, 1), 1);
        assert_eq!(levenshtein_with_costs("abc", "abd", 1, 1, 5), 2);
        assert_eq!(levenshtein_with_costs("abc", "ab", 1, 1, 1), 1);
        assert_eq!(levenshtein_with_costs("abc", "ab", 7, 1, 1), 1);
        assert_eq!(levenshtein_with_costs("ab", "abc", 7, 1, 1), 7);
        assert_eq!(levenshtein_with_costs("", "abc", 2, 3, 4), 6);
        assert_eq!(levenshtein_with_costs("abc", "", 2, 3, 4), 9);
    }

    #[test]
    fn damerau_levenshtein_handles_transpositions() {
        assert_eq!(damerau_levenshtein("ca", "ac"), 1);
        assert_eq!(damerau_levenshtein("abcd", "abdc"), 1);
        assert_eq!(damerau_levenshtein("kitten", "sitting"), 3);
        assert_eq!(damerau_levenshtein("", "abc"), 3);
        assert_eq!(damerau_levenshtein("abc", ""), 3);
        assert_eq!(damerau_levenshtein("é中", "中é"), 1);
    }

    #[test]
    fn levenshtein_memory_is_bounded_on_large_input() {
        let left = "a".repeat(2_000);
        let right = "a".repeat(1_999) + "b";
        assert_eq!(levenshtein(&left, &right), 1);
        assert_eq!(damerau_levenshtein(&left, &right), 1);
        assert_eq!(levenshtein_ins_del(&left, &right), 2);
    }

    #[test]
    fn show_trgm_matches_pg_trgm_padding() {
        assert_eq!(
            show_trgm("foo"),
            vec![
                "  f".to_string(),
                " fo".to_string(),
                "foo".to_string(),
                "oo ".to_string()
            ]
        );
        assert_eq!(
            show_trgm("hello"),
            vec![
                "  h".to_string(),
                " he".to_string(),
                "ell".to_string(),
                "hel".to_string(),
                "llo".to_string(),
                "lo ".to_string(),
            ]
        );
        assert!(show_trgm("").is_empty());
    }

    #[test]
    fn show_trgm_handles_words_and_case() {
        assert_eq!(show_trgm("Foo"), show_trgm("foo"));
        let trigrams = show_trgm("foo bar");
        assert!(trigrams.contains(&"  f".to_string()));
        assert!(trigrams.contains(&"  b".to_string()));
        assert!(trigrams.contains(&"ar ".to_string()));
        assert!(!trigrams.contains(&"o b".to_string()));
    }

    #[test]
    fn similarity_matches_pg_trgm_definition() {
        assert_eq!(similarity("foo", "foo"), 1.0);
        assert_eq!(similarity("foo", "bar"), 0.0);
        assert_eq!(similarity("", ""), 0.0);
        assert_eq!(similarity("", "foo"), 0.0);
        let value = similarity("foo", "food");
        assert!((value - 0.5).abs() < 1e-6, "{value}");
        let value = similarity("word", "words");
        assert!((value - 4.0 / 7.0).abs() < 1e-6, "{value}");
    }

    #[test]
    fn word_similarity_matches_best_extent() {
        assert_eq!(word_similarity("foo", "foo"), 1.0);
        assert_eq!(word_similarity("foo", "xxx"), 0.0);
        assert_eq!(word_similarity("", "foo"), 0.0);
        assert_eq!(word_similarity("foo", ""), 0.0);
        let value = word_similarity("foo", "a foo b");
        assert!((value - 1.0).abs() < 1e-6, "{value}");
        let value = word_similarity("foo", "foobar");
        assert!((0.0..=1.0).contains(&value));
    }

    #[test]
    fn no_panic_random_text_matching() {
        let mut state = 0x5EED_1234_ABCD_9876_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        let alphabet = ['a', 'Z', 'é', '中', 'ß', ' ', '_', '\u{301}', '😀', 'ø'];
        for _ in 0..300 {
            let text_len = (next() % 12) as usize;
            let text: String = (0..text_len)
                .map(|_| alphabet[(next() as usize) % alphabet.len()])
                .collect();
            let other_len = (next() % 12) as usize;
            let other: String = (0..other_len)
                .map(|_| alphabet[(next() as usize) % alphabet.len()])
                .collect();

            let _ = unaccent(&text);
            let _ = soundex(&text);
            let _ = difference(&text, &other);
            let _ = levenshtein(&text, &other);
            let _ = levenshtein_ins_del(&text, &other);
            let _ = levenshtein_with_costs(&text, &other, 2, 3, 4);
            let _ = damerau_levenshtein(&text, &other);
            let _ = similarity(&text, &other);
            let _ = word_similarity(&text, &other);
            let _ = show_trgm(&text);
            for encoding in [
                Encoding::Latin1,
                Encoding::Latin2,
                Encoding::Win1250,
                Encoding::Utf8,
                Encoding::Ascii,
                Encoding::Unsupported("EUC_JP"),
            ] {
                let _ = to_ascii(&text, encoding);
            }
        }
    }

    #[test]
    fn to_ascii_transliterates_latin_encodings() {
        assert_eq!(to_ascii("café", Encoding::Latin1).unwrap(), "cafe");
        assert_eq!(to_ascii("Łódź", Encoding::Latin2).unwrap(), "Lodz");
        assert_eq!(
            to_ascii("Žluťoučký", Encoding::Win1250).unwrap(),
            "Zlutoucky"
        );
        assert_eq!(to_ascii("straße", Encoding::Latin1).unwrap(), "strasse");
        assert_eq!(to_ascii("abc", Encoding::Ascii).unwrap(), "abc");
    }

    #[test]
    fn to_ascii_reports_unrepresentable_and_unsupported() {
        assert_eq!(
            to_ascii("€", Encoding::Latin1).unwrap_err(),
            EncodingError::Unrepresentable { character: '€' }
        );
        assert_eq!(
            to_ascii("é", Encoding::Ascii).unwrap_err(),
            EncodingError::Unrepresentable { character: 'é' }
        );
        assert_eq!(
            to_ascii("abc", Encoding::Unsupported("EUC_JP")).unwrap_err(),
            EncodingError::UnsupportedEncoding("EUC_JP".to_string())
        );
        assert_eq!(to_ascii("€", Encoding::Win1250).unwrap(), "?");
    }
}
