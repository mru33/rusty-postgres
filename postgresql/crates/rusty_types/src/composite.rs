//! PostgreSQL composite type text format.
//!
//! A composite value is rendered as `(field1,field2,...)`. Fields are
//! separated by commas; a NULL field is written as nothing between the commas.
//! Fields that are empty or contain commas, parentheses, double quotes,
//! backslashes or whitespace are double-quoted, with embedded quotes and
//! backslashes doubled, matching PostgreSQL's `record_out`.

use crate::datum::Datum;
use crate::error::TypeError;

/// Formats a slice of field values as PostgreSQL composite text.
#[must_use]
pub fn format(fields: &[Datum]) -> String {
    let mut output = String::from("(");
    for (index, field) in fields.iter().enumerate() {
        if index != 0 {
            output.push(',');
        }
        if field.is_null() {
            continue;
        }
        let text = field.to_string();
        write_field(&mut output, &text);
    }
    output.push(')');
    output
}

/// Writes one field in PostgreSQL composite text format.
fn write_field(output: &mut String, text: &str) {
    if needs_quotes(text) {
        output.push('"');
        for character in text.chars() {
            output.push(character);
            if character == '"' || character == '\\' {
                output.push(character);
            }
        }
        output.push('"');
    } else {
        output.push_str(text);
    }
}

/// Returns whether a composite field needs double quotes.
fn needs_quotes(text: &str) -> bool {
    text.is_empty()
        || text.chars().any(|character| {
            character.is_whitespace() || matches!(character, '(' | ')' | '"' | '\\' | ',')
        })
}

/// Parses PostgreSQL composite text into its field values.
///
/// Each returned `None` is a NULL field and each `Some` is the unescaped text
/// of a non-NULL field. Both backslash escapes and doubled double quotes are
/// accepted inside quoted fields.
///
/// # Errors
///
/// Returns [`TypeError::InvalidInput`] when the input is not a valid composite
/// literal, for example when it is missing its outer parentheses, has an
/// unterminated quote, or has text after a closing quote that is not a comma
/// or the closing parenthesis.
pub fn parse(input: &str) -> Result<Vec<Option<String>>, TypeError> {
    let text = input.trim();
    let Some(inner) = text
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return Err(invalid(input));
    };
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let characters: Vec<char> = inner.chars().collect();
    let mut position = 0;
    let mut fields = Vec::new();
    loop {
        while position < characters.len() && characters[position].is_whitespace() {
            position += 1;
        }
        if position >= characters.len() {
            fields.push(None);
            break;
        }
        if characters[position] == '"' {
            position += 1;
            let mut field = String::new();
            let mut closed = false;
            while position < characters.len() {
                match characters[position] {
                    '"' => {
                        if characters.get(position + 1) == Some(&'"') {
                            field.push('"');
                            position += 2;
                        } else {
                            position += 1;
                            closed = true;
                            break;
                        }
                    }
                    '\\' => {
                        position += 1;
                        if let Some(escaped) = characters.get(position) {
                            field.push(*escaped);
                            position += 1;
                        } else {
                            return Err(invalid(input));
                        }
                    }
                    character => {
                        field.push(character);
                        position += 1;
                    }
                }
            }
            if !closed {
                return Err(invalid(input));
            }
            while position < characters.len() && characters[position].is_whitespace() {
                position += 1;
            }
            fields.push(Some(field));
        } else {
            let mut field = String::new();
            let mut depth = 0usize;
            while position < characters.len() {
                match characters[position] {
                    '\\' => {
                        position += 1;
                        if let Some(escaped) = characters.get(position) {
                            field.push(*escaped);
                            position += 1;
                        } else {
                            return Err(invalid(input));
                        }
                    }
                    '(' => {
                        depth += 1;
                        field.push('(');
                        position += 1;
                    }
                    ')' => {
                        if depth == 0 {
                            return Err(invalid(input));
                        }
                        depth -= 1;
                        field.push(')');
                        position += 1;
                    }
                    ',' if depth == 0 => break,
                    character => {
                        field.push(character);
                        position += 1;
                    }
                }
            }
            let trimmed = field.trim_end();
            if trimmed.is_empty() {
                fields.push(None);
            } else {
                fields.push(Some(trimmed.to_owned()));
            }
        }
        if position >= characters.len() {
            break;
        }
        if characters[position] != ',' {
            return Err(invalid(input));
        }
        position += 1;
        if position >= characters.len() {
            fields.push(None);
            break;
        }
    }
    Ok(fields)
}

/// Builds an invalid composite literal error.
fn invalid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("malformed record literal: {input:?}"))
}

#[cfg(test)]
mod tests {
    use super::{format, parse};
    use crate::datum::Datum;

    #[test]
    fn formats_and_parses_simple_fields() {
        let text = format(&[Datum::Int4(1), Datum::Text("x".to_owned())]);
        assert_eq!(text, "(1,x)");
        assert_eq!(
            parse(&text).unwrap(),
            vec![Some("1".to_owned()), Some("x".to_owned())]
        );
    }

    #[test]
    fn formats_and_parses_nulls_and_empty_strings() {
        let text = format(&[Datum::Int4(2), Datum::Null, Datum::Text(String::new())]);
        assert_eq!(text, "(2,,\"\")");
        assert_eq!(
            parse(&text).unwrap(),
            vec![Some("2".to_owned()), None, Some(String::new()),]
        );
        assert_eq!(parse("(1,)").unwrap(), vec![Some("1".to_owned()), None]);
    }

    #[test]
    fn quotes_and_unescapes_special_characters() {
        let text = format(&[
            Datum::Int4(4),
            Datum::Text("a,b".to_owned()),
            Datum::Text("c\"d".to_owned()),
            Datum::Text("e\\f".to_owned()),
        ]);
        assert_eq!(text, "(4,\"a,b\",\"c\"\"d\",\"e\\\\f\")");
        assert_eq!(
            parse(&text).unwrap(),
            vec![
                Some("4".to_owned()),
                Some("a,b".to_owned()),
                Some("c\"d".to_owned()),
                Some("e\\f".to_owned()),
            ]
        );
        assert_eq!(
            parse("(\"a\"\"b\")").unwrap(),
            vec![Some("a\"b".to_owned())]
        );
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(parse("1,x").is_err());
        assert!(parse("(\"unterminated)").is_err());
        assert!(parse("(\"a\"b)").is_err());
    }
}
