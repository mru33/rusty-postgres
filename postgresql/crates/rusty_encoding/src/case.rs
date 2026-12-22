//! Case conversion using Unicode's simple character mappings.

/// Returns `text` with every character mapped to lower case.
pub fn lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        out.extend(character.to_lowercase());
    }
    out
}

/// Returns `text` with every character mapped to upper case.
pub fn upper(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        out.extend(character.to_uppercase());
    }
    out
}

/// Capitalises the first character of every word and lowercases the rest.
///
/// A word is a run of alphanumeric characters; every other character is left
/// unchanged and separates words.
pub fn initcap(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at_word_start = true;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if at_word_start {
                out.extend(character.to_uppercase());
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
        // Simple per-character mapping: no context-sensitive final sigma.
        assert_eq!(lower("ΣΟΦΟΣ"), "σοφοσ");
        assert_eq!(upper("straße"), "STRASSE");
        assert_eq!(lower("中"), "中");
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
}
