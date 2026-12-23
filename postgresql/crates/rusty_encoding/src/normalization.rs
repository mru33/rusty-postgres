//! Unicode normalization forms NFC, NFD, NFKC and NFKD.
//!
//! The decomposition, combining-class and composition tables are generated from
//! the Unicode Character Database (UCD). Hangul syllables are decomposed and
//! composed algorithmically rather than stored in the tables.
//!
//! Normalization is opt-in. PostgreSQL does not normalize text implicitly, so
//! nothing in this crate normalizes unless the caller asks for it, for example
//! through [`Normalizer`], [`Normalized`](crate::Normalized) or
//! [`case_fold_normalized`](crate::case_fold_normalized).

use crate::normalization_tables::{
    CANONICAL_DECOMPOSITIONS, COMBINING_CLASSES, COMPATIBILITY_DECOMPOSITIONS, COMPOSITION_PAIRS,
    COMPOSITION_SECONDS,
};

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

/// A Unicode normalization form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NormalizationForm {
    /// Canonical composition (NFC).
    Nfc,
    /// Canonical decomposition (NFD).
    Nfd,
    /// Compatibility composition (NFKC).
    Nfkc,
    /// Compatibility decomposition (NFKD).
    Nfkd,
}

impl NormalizationForm {
    fn compatibility(self) -> bool {
        matches!(self, Self::Nfkc | Self::Nfkd)
    }

    fn compose(self) -> bool {
        matches!(self, Self::Nfc | Self::Nfkc)
    }
}

fn is_hangul_syllable(character: char) -> bool {
    (S_BASE..S_BASE + S_COUNT).contains(&(character as u32))
}

fn is_hangul_jamo(character: char) -> bool {
    let code = character as u32;
    (L_BASE..L_BASE + L_COUNT).contains(&code)
        || (V_BASE..V_BASE + V_COUNT).contains(&code)
        || (T_BASE..T_BASE + T_COUNT).contains(&code)
}

pub(crate) fn combining_class(character: char) -> u8 {
    COMBINING_CLASSES
        .binary_search_by_key(&character, |&(key, _)| key)
        .map(|index| COMBINING_CLASSES[index].1)
        .unwrap_or(0)
}

fn decomposition(character: char, compatibility: bool) -> Option<&'static str> {
    if compatibility
        && let Ok(index) =
            COMPATIBILITY_DECOMPOSITIONS.binary_search_by_key(&character, |&(key, _)| key)
    {
        return Some(COMPATIBILITY_DECOMPOSITIONS[index].1);
    }
    CANONICAL_DECOMPOSITIONS
        .binary_search_by_key(&character, |&(key, _)| key)
        .ok()
        .map(|index| CANONICAL_DECOMPOSITIONS[index].1)
}

fn compose_pair(first: char, second: char) -> Option<char> {
    let first_code = first as u32;
    let second_code = second as u32;

    if (L_BASE..L_BASE + L_COUNT).contains(&first_code)
        && (V_BASE..V_BASE + V_COUNT).contains(&second_code)
    {
        let l_index = first_code - L_BASE;
        let v_index = second_code - V_BASE;
        return char::from_u32(S_BASE + (l_index * V_COUNT + v_index) * T_COUNT);
    }

    if is_hangul_syllable(first)
        && (first_code - S_BASE) % T_COUNT == 0
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&second_code)
    {
        return char::from_u32(first_code + (second_code - T_BASE));
    }

    COMPOSITION_PAIRS
        .binary_search_by_key(&(first, second), |&(a, b, _)| (a, b))
        .ok()
        .map(|index| COMPOSITION_PAIRS[index].2)
}

fn push_hangul_decomposition_reverse(character: char, out: &mut Vec<char>) {
    let index = character as u32 - S_BASE;
    let l = L_BASE + index / N_COUNT;
    let v = V_BASE + (index % N_COUNT) / T_COUNT;
    let t = T_BASE + index % T_COUNT;
    if t != T_BASE {
        out.push(char::from_u32(t).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out.push(char::from_u32(v).unwrap_or(char::REPLACEMENT_CHARACTER));
    out.push(char::from_u32(l).unwrap_or(char::REPLACEMENT_CHARACTER));
}

fn push_decomposition_reverse(character: char, compatibility: bool, out: &mut Vec<char>) {
    if is_hangul_syllable(character) {
        push_hangul_decomposition_reverse(character, out);
        return;
    }
    if let Some(mapping) = decomposition(character, compatibility) {
        for mapped in mapping.chars().rev() {
            push_decomposition_reverse(mapped, compatibility, out);
        }
    } else {
        out.push(character);
    }
}

fn canonical_order(characters: &mut [char]) {
    let mut index = 0;
    while index < characters.len() {
        if combining_class(characters[index]) == 0 {
            index += 1;
            continue;
        }
        let start = index;
        while index < characters.len() && combining_class(characters[index]) != 0 {
            index += 1;
        }
        let mut position = start + 1;
        while position < index {
            let character = characters[position];
            let class = combining_class(character);
            let mut insertion = position;
            while insertion > start && combining_class(characters[insertion - 1]) > class {
                characters[insertion] = characters[insertion - 1];
                insertion -= 1;
            }
            characters[insertion] = character;
            position += 1;
        }
    }
}

fn compose_into(characters: &[char], out: &mut Vec<char>) {
    let mut last_starter: Option<usize> = None;
    let mut last_class = 0_u8;
    for &character in characters {
        let class = combining_class(character);
        if let Some(index) = last_starter
            && (last_class < class || (last_class == 0 && class == 0))
            && let Some(composite) = compose_pair(out[index], character)
        {
            out[index] = composite;
            continue;
        }
        if class == 0 {
            last_starter = Some(out.len());
        }
        last_class = class;
        out.push(character);
    }
}

/// Returns `text` normalized to `form`.
pub fn normalize(text: &str, form: NormalizationForm) -> String {
    Normalizer::new(text, form).collect()
}

/// Returns whether `text` is already in `form`.
///
/// A conservative quick check answers immediately for text that cannot change
/// under normalization; other text is compared against its normalized form.
pub fn is_normalized(text: &str, form: NormalizationForm) -> bool {
    if quick_check_yes(text, form) {
        return true;
    }
    normalize(text, form) == text
}

/// Returns whether `a` and `b` are equal after normalizing both to `form`.
pub fn normalize_eq(a: &str, b: &str, form: NormalizationForm) -> bool {
    a == b || normalize(a, form) == normalize(b, form)
}

fn quick_check_yes(text: &str, form: NormalizationForm) -> bool {
    let compatibility = form.compatibility();
    for character in text.chars() {
        if combining_class(character) != 0 {
            return false;
        }
        if is_hangul_syllable(character) || is_hangul_jamo(character) {
            return false;
        }
        if decomposition(character, compatibility).is_some() {
            return false;
        }
        if form.compose() && COMPOSITION_SECONDS.binary_search(&character).is_ok() {
            return false;
        }
    }
    true
}

/// A streaming normalizer.
///
/// It buffers at most one starter together with its combining sequence, so
/// memory use does not grow with the length of the input.
#[derive(Clone)]
pub struct Normalizer<'a> {
    input: std::str::Chars<'a>,
    form: NormalizationForm,
    decomposition_stack: Vec<char>,
    segment: Vec<char>,
    ready: Vec<char>,
    ready_position: usize,
}

impl<'a> Normalizer<'a> {
    /// Creates a normalizer for `text` producing `form`.
    pub fn new(text: &'a str, form: NormalizationForm) -> Self {
        Self {
            input: text.chars(),
            form,
            decomposition_stack: Vec::new(),
            segment: Vec::new(),
            ready: Vec::new(),
            ready_position: 0,
        }
    }

    fn next_decomposed(&mut self) -> Option<char> {
        loop {
            if let Some(character) = self.decomposition_stack.pop() {
                return Some(character);
            }
            let character = self.input.next()?;
            push_decomposition_reverse(
                character,
                self.form.compatibility(),
                &mut self.decomposition_stack,
            );
        }
    }

    fn feed(&mut self, character: char) {
        if combining_class(character) == 0 {
            if self.form.compose() {
                self.feed_starter_composing(character);
            } else {
                self.finish_segment();
                self.segment.push(character);
            }
            return;
        }

        self.segment.push(character);
        let class = combining_class(character);
        let mut index = self.segment.len() - 1;
        while index > 0 {
            let previous = combining_class(self.segment[index - 1]);
            if previous == 0 || previous <= class {
                break;
            }
            self.segment.swap(index - 1, index);
            index -= 1;
        }
    }

    fn feed_starter_composing(&mut self, character: char) {
        if self.segment.is_empty() {
            self.segment.push(character);
            return;
        }

        let mut ordered = std::mem::take(&mut self.segment);
        canonical_order(&mut ordered);
        let mut composed = Vec::with_capacity(ordered.len());
        compose_into(&ordered, &mut composed);

        if let Some(&last) = composed.last()
            && combining_class(last) == 0
            && let Some(composite) = compose_pair(last, character)
        {
            self.ready
                .extend_from_slice(&composed[..composed.len() - 1]);
            self.segment.push(composite);
            return;
        }

        self.ready.extend(composed);
        self.segment.push(character);
    }

    fn finish_segment(&mut self) {
        if self.segment.is_empty() {
            return;
        }
        let mut ordered = std::mem::take(&mut self.segment);
        canonical_order(&mut ordered);
        if self.form.compose() {
            compose_into(&ordered, &mut self.ready);
        } else {
            self.ready.extend(ordered);
        }
    }
}

impl Iterator for Normalizer<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        loop {
            if self.ready_position < self.ready.len() {
                let character = self.ready[self.ready_position];
                self.ready_position += 1;
                return Some(character);
            }
            self.ready.clear();
            self.ready_position = 0;

            match self.next_decomposed() {
                Some(character) => self.feed(character),
                None => {
                    self.finish_segment();
                    if self.ready.is_empty() {
                        return None;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::case_fold_normalized;
    use crate::collation::{C, Collation, Normalized};
    use std::cmp::Ordering;

    const FORMS: [NormalizationForm; 4] = [
        NormalizationForm::Nfc,
        NormalizationForm::Nfd,
        NormalizationForm::Nfkc,
        NormalizationForm::Nfkd,
    ];

    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state
    }

    fn random_text(state: &mut u64, max_len: u64) -> String {
        let len = next_random(state) % max_len;
        (0..len)
            .filter_map(|_| char::from_u32((next_random(state) % 0x110000) as u32))
            .collect()
    }

    #[test]
    fn nfc_composes_e_acute() {
        assert_eq!(normalize("e\u{301}", NormalizationForm::Nfc), "é");
        assert_eq!(normalize("é", NormalizationForm::Nfc), "é");
        assert_eq!(normalize("e\u{301}", NormalizationForm::Nfd), "e\u{301}");
    }

    #[test]
    fn nfd_decomposes_e_acute() {
        assert_eq!(normalize("é", NormalizationForm::Nfd), "e\u{301}");
        assert_eq!(normalize("é", NormalizationForm::Nfkd), "e\u{301}");
    }

    #[test]
    fn angstrom_singleton_decomposes_recursively() {
        assert_eq!(normalize("Å", NormalizationForm::Nfd), "A\u{30A}");
        assert_eq!(normalize("Å", NormalizationForm::Nfd), "A\u{30A}");
        assert_eq!(normalize("A\u{30A}", NormalizationForm::Nfc), "Å");
    }

    #[test]
    fn compatibility_forms_expand_ligatures() {
        assert_eq!(normalize("ﬁ", NormalizationForm::Nfkd), "fi");
        assert_eq!(normalize("ﬁ", NormalizationForm::Nfkc), "fi");
        assert_eq!(normalize("ﬁ", NormalizationForm::Nfd), "ﬁ");
        assert_eq!(normalize("ﬁ", NormalizationForm::Nfc), "ﬁ");
        assert_eq!(normalize("ﬃ", NormalizationForm::Nfkd), "ffi");
    }

    #[test]
    fn compatibility_forms_expand_other_characters() {
        assert_eq!(normalize("½", NormalizationForm::Nfkc), "1⁄2");
        assert_eq!(normalize("①", NormalizationForm::Nfkc), "1");
        assert_eq!(normalize("㎏", NormalizationForm::Nfkd), "kg");
    }

    #[test]
    fn hangul_decomposes_and_composes() {
        let syllable = "한";
        assert_eq!(
            normalize(syllable, NormalizationForm::Nfd),
            "\u{1112}\u{1161}\u{11AB}"
        );
        assert_eq!(
            normalize("\u{1112}\u{1161}\u{11AB}", NormalizationForm::Nfc),
            syllable
        );
        assert_eq!(
            normalize(syllable, NormalizationForm::Nfkd),
            "\u{1112}\u{1161}\u{11AB}"
        );
    }

    #[test]
    fn hangul_partial_composition() {
        assert_eq!(normalize("\u{1112}\u{1161}", NormalizationForm::Nfc), "하");
        assert_eq!(normalize("하\u{11AB}", NormalizationForm::Nfc), "한");
        assert_eq!(normalize("하", NormalizationForm::Nfd), "\u{1112}\u{1161}");
    }

    #[test]
    fn combining_marks_are_canonically_ordered() {
        let text = "a\u{315}\u{300}";
        assert_eq!(normalize(text, NormalizationForm::Nfd), "a\u{300}\u{315}");
        assert_eq!(normalize(text, NormalizationForm::Nfc), "à\u{315}");
        assert_eq!(
            normalize("a\u{300}\u{315}", NormalizationForm::Nfd),
            "a\u{300}\u{315}"
        );
    }

    #[test]
    fn composition_exclusions_do_not_recompose() {
        let excluded = "\u{344}";
        let decomposed = normalize(excluded, NormalizationForm::Nfd);
        assert_eq!(decomposed, "\u{308}\u{301}");
        assert_eq!(normalize(&decomposed, NormalizationForm::Nfc), decomposed);
        assert_eq!(normalize(excluded, NormalizationForm::Nfc), decomposed);
    }

    #[test]
    fn nfc_idempotent() {
        assert_idempotent(NormalizationForm::Nfc);
    }

    #[test]
    fn nfd_idempotent() {
        assert_idempotent(NormalizationForm::Nfd);
    }

    #[test]
    fn nfkc_idempotent() {
        assert_idempotent(NormalizationForm::Nfkc);
    }

    #[test]
    fn nfkd_idempotent() {
        assert_idempotent(NormalizationForm::Nfkd);
    }

    fn assert_idempotent(form: NormalizationForm) {
        for text in [
            "é",
            "e\u{301}",
            "한",
            "ﬁ",
            "Å",
            "\u{344}",
            "a\u{315}\u{300}",
            "①",
            "",
        ] {
            let once = normalize(text, form);
            assert_eq!(normalize(&once, form), once, "{text:?} in {form:?}");
        }
    }

    #[test]
    fn quick_check_agrees_with_full_normalization() {
        let mut state = 0x1234_5678_9ABC_DEF0;
        for _ in 0..500 {
            let text = random_text(&mut state, 12);
            for form in FORMS {
                assert_eq!(
                    is_normalized(&text, form),
                    normalize(&text, form) == text,
                    "{text:?} in {form:?}"
                );
            }
        }
    }

    #[test]
    fn normalized_collation_treats_canonical_equivalents_as_equal() {
        let collation = Normalized::new(C, NormalizationForm::Nfc);
        assert!(collation.eq("é", "e\u{301}"));
        assert_eq!(collation.compare("é", "e\u{301}"), Ordering::Equal);
        assert!(!C.eq("é", "e\u{301}"));
    }

    #[test]
    fn normalized_collation_orders_by_normalized_form() {
        let collation = Normalized::new(C, NormalizationForm::Nfc);
        assert_eq!(collation.compare("e\u{301}", "f"), Ordering::Greater);
        assert_eq!(collation.compare("f", "é"), Ordering::Less);
    }

    #[test]
    fn normalized_collation_sort_key_matches_compare() {
        let collation = Normalized::new(C, NormalizationForm::Nfc);
        let samples = ["é", "e\u{301}", "e", "f", "한", "\u{1112}\u{1161}"];
        for a in samples {
            for b in samples {
                let key_a = collation.sort_key(a).unwrap();
                let key_b = collation.sort_key(b).unwrap();
                assert_eq!(key_a.cmp(&key_b), collation.compare(a, b), "{a:?} vs {b:?}");
            }
        }
        assert_eq!(collation.form(), NormalizationForm::Nfc);
        assert_eq!(collation.inner().name(), "C");
    }

    #[test]
    fn normalized_collation_compatibility_form() {
        let collation = Normalized::new(C, NormalizationForm::Nfkc);
        assert!(collation.eq("ﬁ", "fi"));
        assert!(collation.eq("①", "1"));
        assert!(!Normalized::new(C, NormalizationForm::Nfc).eq("ﬁ", "fi"));
    }

    #[test]
    fn normalizer_stream_equals_slice() {
        let mut state = 0xDEAD_BEEF_CAFE_BABE;
        for _ in 0..300 {
            let text = random_text(&mut state, 16);
            for form in FORMS {
                let streamed: String = Normalizer::new(&text, form).collect();
                assert_eq!(streamed, normalize(&text, form), "{text:?} in {form:?}");
            }
        }
    }

    #[test]
    fn normalizer_stream_is_incremental() {
        let text = format!("{}é", "a".repeat(100_000));
        let expected: String = normalize(&text, NormalizationForm::Nfd);
        let streamed: String = Normalizer::new(&text, NormalizationForm::Nfd)
            .take(5)
            .collect();
        assert_eq!(streamed, expected.chars().take(5).collect::<String>());
    }

    #[test]
    fn case_fold_normalized_helper() {
        assert_eq!(
            case_fold_normalized("ẞ", NormalizationForm::Nfc),
            normalize("ss", NormalizationForm::Nfc)
        );
        assert_eq!(
            case_fold_normalized("İ", NormalizationForm::Nfc),
            normalize("i\u{307}", NormalizationForm::Nfc)
        );
    }

    #[test]
    fn normalize_eq_only_within_a_form() {
        assert!(normalize_eq("é", "e\u{301}", NormalizationForm::Nfc));
        assert!(normalize_eq("é", "e\u{301}", NormalizationForm::Nfd));
        assert!(normalize_eq("é", "e\u{301}", NormalizationForm::Nfkc));
        assert!(!normalize_eq("ﬁ", "fi", NormalizationForm::Nfc));
        assert!(normalize_eq("ﬁ", "fi", NormalizationForm::Nfkc));
    }

    #[test]
    fn no_panic_random_code_points() {
        let mut state = 0x0BAD_F00D_1234_5678;
        for _ in 0..400 {
            let text = random_text(&mut state, 10);
            let other = random_text(&mut state, 10);
            for form in FORMS {
                let normalized = normalize(&text, form);
                assert_eq!(normalize(&normalized, form), normalized);
                assert_eq!(is_normalized(&text, form), normalized == text);
                let streamed: String = Normalizer::new(&text, form).collect();
                assert_eq!(streamed, normalized);
                let _ = normalize_eq(&text, &other, form);
            }
        }
    }
}
