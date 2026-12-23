//! Text-search functions over [`TsVector`] and [`TsQuery`].

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_FLOAT4, OID_INT4, OID_TEXT, OID_TSQUERY, OID_TSVECTOR};
use rusty_types::tsquery::{
    TsQuery, TsQueryLexeme, phraseto_tsquery as phrase_query, plainto_tsquery as plain_query,
    simple_words, to_tsquery as parse_query,
};
use rusty_types::tsvector::{TsVector, Weight};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers text-search functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "to_tsvector",
        &[OID_TEXT],
        OID_TSVECTOR,
        true,
        to_tsvector,
    )?;
    scalar(
        registry,
        "to_tsvector",
        &[OID_TEXT, OID_TEXT],
        OID_TSVECTOR,
        true,
        to_tsvector_config,
    )?;
    scalar(
        registry,
        "to_tsquery",
        &[OID_TEXT],
        OID_TSQUERY,
        true,
        to_tsquery,
    )?;
    scalar(
        registry,
        "to_tsquery",
        &[OID_TEXT, OID_TEXT],
        OID_TSQUERY,
        true,
        to_tsquery_config,
    )?;
    scalar(
        registry,
        "plainto_tsquery",
        &[OID_TEXT],
        OID_TSQUERY,
        true,
        plainto_tsquery,
    )?;
    scalar(
        registry,
        "plainto_tsquery",
        &[OID_TEXT, OID_TEXT],
        OID_TSQUERY,
        true,
        plainto_tsquery_config,
    )?;
    scalar(
        registry,
        "phraseto_tsquery",
        &[OID_TEXT],
        OID_TSQUERY,
        true,
        phraseto_tsquery,
    )?;
    scalar(
        registry,
        "phraseto_tsquery",
        &[OID_TEXT, OID_TEXT],
        OID_TSQUERY,
        true,
        phraseto_tsquery_config,
    )?;
    scalar(
        registry,
        "@@",
        &[OID_TSVECTOR, OID_TSQUERY],
        OID_BOOL,
        true,
        vector_matches_query,
    )?;
    scalar(
        registry,
        "@@",
        &[OID_TSQUERY, OID_TSVECTOR],
        OID_BOOL,
        true,
        query_matches_vector,
    )?;
    scalar(
        registry,
        "&&",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_TSQUERY,
        true,
        query_and,
    )?;
    scalar(
        registry,
        "||",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_TSQUERY,
        true,
        query_or,
    )?;
    scalar(registry, "!!", &[OID_TSQUERY], OID_TSQUERY, true, query_not)?;
    scalar(
        registry,
        "||",
        &[OID_TSVECTOR, OID_TSVECTOR],
        OID_TSVECTOR,
        true,
        vector_concat,
    )?;
    scalar(
        registry,
        "setweight",
        &[OID_TSVECTOR, OID_TEXT],
        OID_TSVECTOR,
        true,
        setweight,
    )?;
    scalar(
        registry,
        "strip",
        &[OID_TSVECTOR],
        OID_TSVECTOR,
        true,
        strip,
    )?;
    scalar(registry, "length", &[OID_TSVECTOR], OID_INT4, true, length)?;
    scalar(registry, "numnode", &[OID_TSQUERY], OID_INT4, true, numnode)?;
    scalar(
        registry,
        "ts_rank",
        &[OID_TSVECTOR, OID_TSQUERY],
        OID_FLOAT4,
        true,
        ts_rank,
    )?;
    scalar(
        registry,
        "ts_headline",
        &[OID_TEXT, OID_TSQUERY],
        OID_TEXT,
        true,
        ts_headline,
    )?;
    Ok(())
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts a tsvector argument.
fn tsvector_arg(args: &[Datum], index: usize) -> Result<&TsVector, FuncError> {
    match args.get(index) {
        Some(Datum::TsVector(value)) => Ok(value),
        other => Err(wrong_type("tsvector", other)),
    }
}

/// Extracts a tsquery argument.
fn tsquery_arg(args: &[Datum], index: usize) -> Result<&TsQuery, FuncError> {
    match args.get(index) {
        Some(Datum::TsQuery(value)) => Ok(value),
        other => Err(wrong_type("tsquery", other)),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Parses a tsvector literal, quoting each word.
fn build_vector(words: &[String]) -> Result<TsVector, FuncError> {
    let mut literal = String::new();
    for (index, word) in words.iter().enumerate() {
        if index != 0 {
            literal.push(' ');
        }
        literal.push('\'');
        for character in word.chars() {
            if character == '\'' || character == '\\' {
                literal.push('\\');
            }
            literal.push(character);
        }
        literal.push_str(&format!("':{}", index + 1));
    }
    TsVector::parse(&literal).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `to_tsvector(text)`.
fn to_tsvector(args: &[Datum]) -> Result<Datum, FuncError> {
    let words = simple_words(text_arg(args, 0)?, &[]);
    Ok(Datum::TsVector(build_vector(&words)?))
}

/// `to_tsvector(config, text)`; the configuration name is accepted but the
/// default empty stopword list is used.
fn to_tsvector_config(args: &[Datum]) -> Result<Datum, FuncError> {
    text_arg(args, 0)?;
    to_tsvector(&args[1..])
}

/// `to_tsquery(text)`.
fn to_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    parse_query(text_arg(args, 0)?)
        .map(Datum::TsQuery)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `to_tsquery(config, text)`.
fn to_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    text_arg(args, 0)?;
    to_tsquery(&args[1..])
}

/// `plainto_tsquery(text)`.
fn plainto_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TsQuery(plain_query(text_arg(args, 0)?)))
}

/// `plainto_tsquery(config, text)`.
fn plainto_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    text_arg(args, 0)?;
    plainto_tsquery(&args[1..])
}

/// `phraseto_tsquery(text)`.
fn phraseto_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TsQuery(phrase_query(text_arg(args, 0)?)))
}

/// `phraseto_tsquery(config, text)`.
fn phraseto_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    text_arg(args, 0)?;
    phraseto_tsquery(&args[1..])
}

/// `tsvector @@ tsquery`.
fn vector_matches_query(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let query = tsquery_arg(args, 1)?;
    Ok(Datum::Bool(query.matches(vector)))
}

/// `tsquery @@ tsvector`.
fn query_matches_vector(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let vector = tsvector_arg(args, 1)?;
    Ok(Datum::Bool(query.matches(vector)))
}

/// `tsquery && tsquery`.
fn query_and(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = tsquery_arg(args, 0)?;
    let right = tsquery_arg(args, 1)?;
    Ok(Datum::TsQuery(TsQuery::And(
        Box::new(left.clone()),
        Box::new(right.clone()),
    )))
}

/// `tsquery || tsquery`.
fn query_or(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = tsquery_arg(args, 0)?;
    let right = tsquery_arg(args, 1)?;
    Ok(Datum::TsQuery(TsQuery::Or(
        Box::new(left.clone()),
        Box::new(right.clone()),
    )))
}

/// `!! tsquery`: negation.
fn query_not(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = tsquery_arg(args, 0)?;
    Ok(Datum::TsQuery(TsQuery::Not(Box::new(value.clone()))))
}

/// `tsvector || tsvector`.
fn vector_concat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = tsvector_arg(args, 0)?;
    let right = tsvector_arg(args, 1)?;
    Ok(Datum::TsVector(left.concat(right)))
}

/// `setweight(tsvector, text)`.
fn setweight(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let text = text_arg(args, 1)?;
    let weight =
        text.chars().next().and_then(Weight::parse).ok_or_else(|| {
            FuncError::InvalidArgument(format!("unrecognized weight: \"{text}\""))
        })?;
    Ok(Datum::TsVector(vector.setweight(weight)))
}

/// `strip(tsvector)`.
fn strip(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TsVector(tsvector_arg(args, 0)?.strip()))
}

/// `length(tsvector)`.
fn length(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = tsvector_arg(args, 0)?.length();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `numnode(tsquery)`.
fn numnode(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = query_nodes(tsquery_arg(args, 0)?);
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// Counts the lexemes of a query. `NOT` contributes its operand's count.
fn query_nodes(query: &TsQuery) -> usize {
    match query {
        TsQuery::Empty => 0,
        TsQuery::Lexeme(_) => 1,
        TsQuery::And(left, right) | TsQuery::Or(left, right) => {
            query_nodes(left) + query_nodes(right)
        }
        TsQuery::Not(operand) => query_nodes(operand),
        TsQuery::Phrase { left, right, .. } => query_nodes(left) + query_nodes(right),
    }
}

/// The rank contribution of a lexeme weight, matching PostgreSQL's default
/// weights `{D, C, B, A} = {0.1, 0.2, 0.4, 1.0}`.
fn weight_factor(weight: Weight) -> f64 {
    match weight {
        Weight::A => 1.0,
        Weight::B => 0.4,
        Weight::C => 0.2,
        Weight::D => 0.1,
    }
}

/// `ts_rank(tsvector, tsquery)`.
///
/// The score is the sum of the weight factors of matching vector lexemes,
/// and zero when the query does not match. A lexeme without stored positions
/// contributes its default weight.
fn ts_rank(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let query = tsquery_arg(args, 1)?;
    if !query.matches(vector) {
        return Ok(Datum::Float4(0.0));
    }
    let mut lexemes = Vec::new();
    collect_lexemes(query, &mut lexemes);
    let mut rank = 0.0;
    for lexeme in vector.lexemes() {
        let matching: Vec<&TsQueryLexeme> = lexemes
            .iter()
            .copied()
            .filter(|query_lexeme| {
                if query_lexeme.prefix {
                    lexeme.word.starts_with(&query_lexeme.word)
                } else {
                    lexeme.word == query_lexeme.word
                }
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let allowed = |weight: Weight| {
            matching.iter().any(|query_lexeme| {
                query_lexeme.weights.is_empty() || query_lexeme.weights.contains(&weight)
            })
        };
        let factor = lexeme
            .positions
            .iter()
            .filter(|(_, weight)| allowed(*weight))
            .map(|(_, weight)| weight_factor(*weight))
            .fold(0.0_f64, f64::max);
        rank += if factor == 0.0 {
            weight_factor(Weight::D)
        } else {
            factor
        };
    }
    Ok(Datum::Float4(rank as f32))
}

/// Collects the lexeme leaves of a query.
fn collect_lexemes<'a>(query: &'a TsQuery, output: &mut Vec<&'a TsQueryLexeme>) {
    match query {
        TsQuery::Empty => {}
        TsQuery::Lexeme(lexeme) => output.push(lexeme),
        TsQuery::And(left, right) | TsQuery::Or(left, right) => {
            collect_lexemes(left, output);
            collect_lexemes(right, output);
        }
        TsQuery::Not(operand) => collect_lexemes(operand, output),
        TsQuery::Phrase { left, right, .. } => {
            collect_lexemes(left, output);
            collect_lexemes(right, output);
        }
    }
}

/// `ts_headline(text, tsquery)`: recognized but not implemented.
fn ts_headline(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported(
        "ts_headline is not supported".into(),
    ))
}
