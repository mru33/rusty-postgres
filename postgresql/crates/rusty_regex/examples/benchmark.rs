//! Small timing harness for the regex engine.
//!
//! Run with `cargo run -p rusty_regex --example benchmark`.

use std::hint::black_box;
use std::time::Instant;

use rusty_regex::Regex;

fn big_text() -> String {
    let words = ["alpha", "beta", "user@example.com", "hello", "Δέλτα", "42"];
    let mut text = String::with_capacity(1_000_050);
    let mut index = 0;
    while text.len() < 1_000_000 {
        text.push_str(words[index % words.len()]);
        text.push(' ');
        index += 1;
    }
    text
}

fn measure(label: &str, mut work: impl FnMut()) {
    let started = Instant::now();
    work();
    println!("{label:<44} {:?}", started.elapsed());
}

fn main() {
    let text = big_text();
    let ab = format!("{}c", "ab".repeat(500_000));

    let email = Regex::new(r"\w+@\w+").expect("email pattern");
    let alternation = Regex::new("(a|b)*c").expect("alternation pattern");
    let hello = Regex::new_with_flags("hello", true).expect("hello pattern");
    let unicode = Regex::new(r"\p{L}+").expect("unicode pattern");

    measure(r"is_match  \w+@\w+  (1 MB)", || {
        black_box(email.is_match(black_box(&text)));
    });
    measure(r"captures \w+@\w+  (1 MB)", || {
        black_box(email.captures(black_box(&text)));
    });
    measure("is_match  (a|b)*c  (1 MB)", || {
        black_box(alternation.is_match(black_box(&ab)));
    });
    measure("captures (a|b)*c  (1 MB)", || {
        black_box(alternation.captures(black_box(&ab)));
    });
    measure("is_match  (?i)hello (1 MB)", || {
        black_box(hello.is_match(black_box(&text)));
    });
    measure("captures (?i)hello (1 MB)", || {
        black_box(hello.captures(black_box(&text)));
    });
    measure(r"is_match  \p{L}+    (1 MB)", || {
        black_box(unicode.is_match(black_box(&text)));
    });
    measure(r"captures \p{L}+    (1 MB)", || {
        black_box(unicode.captures(black_box(&text)));
    });
}
