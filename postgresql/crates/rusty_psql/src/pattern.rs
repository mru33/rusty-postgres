//! Name-pattern matching for the catalog meta-commands.
//!
//! Matching is case-insensitive. Three forms are accepted:
//!
//! * a plain string matches as a substring;
//! * `*` and `?` are shell-style wildcards (`*` any sequence, `?` one
//!   character), matched against the whole name;
//! * a leading `~` selects a small regular-expression dialect with `^`/`$`
//!   anchors, `.` (any character), and the `*`, `+` and `?` quantifiers.
//!
//! Groups, alternation and character classes are not supported.

/// Whether `pattern` matches `text`.
#[must_use]
pub fn matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.to_lowercase();
    if pattern.is_empty() {
        return true;
    }
    if let Some(regex) = pattern.strip_prefix('~') {
        regex_matches(regex, &text)
    } else if pattern.contains(['*', '?']) {
        wildcard_matches(&pattern, &text)
    } else {
        text.contains(&pattern)
    }
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star = None;
    let mut resume = 0;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            resume = ti;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            resume += 1;
            ti = resume;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn regex_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let anchored_start = pattern.first() == Some(&'^');
    let anchored_end = pattern.last() == Some(&'$') && pattern.len() > usize::from(anchored_start);
    let start = usize::from(anchored_start);
    let end = if anchored_end {
        pattern.len() - 1
    } else {
        pattern.len()
    };
    let pattern = &pattern[start..end];
    let text: Vec<char> = text.chars().collect();

    match (anchored_start, anchored_end) {
        (true, true) => match_full(pattern, &text),
        (true, false) => match_prefix(pattern, &text),
        (false, true) => (0..=text.len()).any(|index| match_full(pattern, &text[index..])),
        (false, false) => (0..=text.len()).any(|index| match_prefix(pattern, &text[index..])),
    }
}

fn match_prefix(pattern: &[char], text: &[char]) -> bool {
    match_from(pattern, text, false)
}

fn match_full(pattern: &[char], text: &[char]) -> bool {
    match_from(pattern, text, true)
}

fn match_from(pattern: &[char], text: &[char], require_end: bool) -> bool {
    let Some(&atom) = pattern.first() else {
        return !require_end || text.is_empty();
    };
    match pattern.get(1) {
        Some('*') => {
            let rest = &pattern[2..];
            if match_from(rest, text, require_end) {
                return true;
            }
            let mut consumed = 0;
            while consumed < text.len() && atom_matches(atom, text[consumed]) {
                consumed += 1;
                if match_from(rest, &text[consumed..], require_end) {
                    return true;
                }
            }
            false
        }
        Some('+') => {
            let rest = &pattern[2..];
            let mut consumed = 0;
            while consumed < text.len() && atom_matches(atom, text[consumed]) {
                consumed += 1;
                if match_from(rest, &text[consumed..], require_end) {
                    return true;
                }
            }
            false
        }
        Some('?') => {
            let rest = &pattern[2..];
            if match_from(rest, text, require_end) {
                return true;
            }
            !text.is_empty()
                && atom_matches(atom, text[0])
                && match_from(rest, &text[1..], require_end)
        }
        _ => {
            !text.is_empty()
                && atom_matches(atom, text[0])
                && match_from(&pattern[1..], &text[1..], require_end)
        }
    }
}

fn atom_matches(atom: char, character: char) -> bool {
    atom == '.' || atom == character
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pattern_matches_everything() {
        assert!(matches("", "anything"));
    }

    #[test]
    fn plain_patterns_are_substrings() {
        assert!(matches("foo", "public.foo"));
        assert!(matches("ALP", "alpha"));
        assert!(!matches("beta", "alpha"));
    }

    #[test]
    fn wildcards_match_the_whole_name() {
        assert!(matches("*foo*", "public.foo"));
        assert!(matches("public.*", "public.foo"));
        assert!(matches("?oo", "foo"));
        assert!(matches("f?o", "foo"));
        assert!(!matches("foo*", "barfoo"));
        assert!(matches("**", "anything"));
    }

    #[test]
    fn regex_anchors() {
        assert!(matches("~^foo.*$", "foobar"));
        assert!(!matches("~^foo.*$", "barfoo"));
        assert!(matches("~bar$", "foobar"));
        assert!(matches("~^foo$", "foo"));
        assert!(!matches("~^foo$", "foobar"));
    }

    #[test]
    fn regex_quantifiers() {
        assert!(matches("~^a+$", "aaa"));
        assert!(!matches("~^a+$", ""));
        assert!(matches("~^a*$", ""));
        assert!(matches("~^ab?c$", "ac"));
        assert!(matches("~^ab?c$", "abc"));
        assert!(matches("~a.c", "xxabcxx"));
    }

    #[test]
    fn regex_dot_is_any_character() {
        assert!(matches("~^.$", "x"));
        assert!(!matches("~^.$", "xy"));
    }

    #[test]
    fn case_is_ignored() {
        assert!(matches("~^FOO$", "foo"));
        assert!(matches("FOO", "foo"));
    }
}
