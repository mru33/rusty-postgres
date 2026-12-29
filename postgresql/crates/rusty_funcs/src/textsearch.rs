//! Text-search functions over [`TsVector`] and [`TsQuery`].

use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::oid::{
    OID_BOOL, OID_CHAR_ARRAY, OID_FLOAT4, OID_INT4, OID_JSON, OID_JSONB, OID_OID,
    OID_REGCONFIG, OID_REGDICTIONARY, OID_TEXT, OID_TSQUERY, OID_TSVECTOR,
};
use rusty_types::tsquery::{TsQuery, TsQueryLexeme, simple_words, to_tsquery as parse_query};
use rusty_types::tsvector::{MAX_POSITION, TsLexeme, TsVector, Weight};

use crate::compare::{cmp, eq, ge, gt, le, lt, ne, register_predicates};
use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{Registry, scalar};
use crate::textsearch_state::{
    DEFAULT_TOKEN_TYPES, TextSearchCatalog, TextSearchConfiguration, configuration_by_oid_with,
    default_parser_tokens, dictionary_by_oid_with, dictionary_name, lexize, lexize_oid_with,
    parser_by_oid_with, resolve_configuration_name_with, resolve_dictionary_name_with,
    resolve_parser_name_with, text_search_catalog, token_type,
};

/// Registers text-search functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let tsvector_pair: &'static [u32] = &[OID_TSVECTOR, OID_TSVECTOR];
    register_predicates(
        registry,
        tsvector_pair,
        &[
            ("tsvector_eq", eq),
            ("tsvector_ne", ne),
            ("tsvector_lt", lt),
            ("tsvector_le", le),
            ("tsvector_gt", gt),
            ("tsvector_ge", ge),
        ],
    )?;
    scalar(registry, "tsvector_cmp", tsvector_pair, OID_INT4, true, cmp)?;
    scalar(
        registry,
        "tsvector_concat",
        tsvector_pair,
        OID_TSVECTOR,
        true,
        vector_concat,
    )?;
    let tsquery_pair: &'static [u32] = &[OID_TSQUERY, OID_TSQUERY];
    register_predicates(
        registry,
        tsquery_pair,
        &[
            ("tsquery_eq", eq),
            ("tsquery_ne", ne),
            ("tsquery_lt", lt),
            ("tsquery_le", le),
            ("tsquery_gt", gt),
            ("tsquery_ge", ge),
        ],
    )?;
    scalar(registry, "tsquery_cmp", tsquery_pair, OID_INT4, true, cmp)?;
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
        &[OID_REGCONFIG, OID_TEXT],
        OID_TSVECTOR,
        true,
        to_tsvector_config,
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
        &[OID_REGCONFIG, OID_TEXT],
        OID_TSQUERY,
        true,
        to_tsquery_config,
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
        &[OID_REGCONFIG, OID_TEXT],
        OID_TSQUERY,
        true,
        plainto_tsquery_config,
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
        "websearch_to_tsquery",
        &[OID_TEXT],
        OID_TSQUERY,
        true,
        websearch_to_tsquery,
    )?;
    scalar(
        registry,
        "websearch_to_tsquery",
        &[OID_REGCONFIG, OID_TEXT],
        OID_TSQUERY,
        true,
        websearch_to_tsquery_config,
    )?;
    scalar(
        registry,
        "websearch_to_tsquery",
        &[OID_TEXT, OID_TEXT],
        OID_TSQUERY,
        true,
        websearch_to_tsquery_config,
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
        &[OID_REGCONFIG, OID_TEXT],
        OID_TSQUERY,
        true,
        phraseto_tsquery_config,
    )?;
    scalar(
        registry,
        "phraseto_tsquery",
        &[OID_TEXT, OID_TEXT],
        OID_TSQUERY,
        true,
        phraseto_tsquery_config,
    )?;
    for name in ["@@", "@@@"] {
        scalar(
            registry,
            name,
            &[OID_TSVECTOR, OID_TSQUERY],
            OID_BOOL,
            true,
            vector_matches_query,
        )?;
        scalar(
            registry,
            name,
            &[OID_TSQUERY, OID_TSVECTOR],
            OID_BOOL,
            true,
            query_matches_vector,
        )?;
    }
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
        "tsquery_and",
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
    scalar(
        registry,
        "tsquery_or",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_TSQUERY,
        true,
        query_or,
    )?;
    scalar(registry, "!!", &[OID_TSQUERY], OID_TSQUERY, true, query_not)?;
    scalar(registry, "tsquery_not", &[OID_TSQUERY], OID_TSQUERY, true, query_not)?;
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
    scalar(
        registry,
        "tsquery_phrase",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_TSQUERY,
        true,
        tsquery_phrase,
    )?;
    scalar(
        registry,
        "tsquery_phrase",
        &[OID_TSQUERY, OID_TSQUERY, OID_INT4],
        OID_TSQUERY,
        true,
        tsquery_phrase_distance,
    )?;
    scalar(
        registry,
        "tsvector_to_array",
        &[OID_TSVECTOR],
        OID_TEXT_ARRAY,
        true,
        tsvector_to_array,
    )?;
    scalar(
        registry,
        "array_to_tsvector",
        &[OID_TEXT_ARRAY],
        OID_TSVECTOR,
        true,
        array_to_tsvector,
    )?;
    scalar(
        registry,
        "setweight",
        &[OID_TSQUERY, OID_TEXT],
        OID_TSQUERY,
        true,
        setweight_query,
    )?;
    scalar(
        registry,
        "ts_rank_cd",
        &[OID_TSVECTOR, OID_TSQUERY],
        OID_FLOAT4,
        true,
        ts_rank_cd,
    )?;
    scalar(
        registry,
        "ts_delete",
        &[OID_TSVECTOR, OID_TEXT],
        OID_TSVECTOR,
        true,
        ts_delete,
    )?;
    scalar(
        registry,
        "ts_filter",
        &[OID_TSVECTOR, OID_CHAR_ARRAY],
        OID_TSVECTOR,
        true,
        ts_filter,
    )?;
    scalar(
        registry,
        "ts_filter",
        &[OID_TSVECTOR, OID_TEXT_ARRAY],
        OID_TSVECTOR,
        true,
        ts_filter,
    )?;
    scalar(
        registry,
        "ts_stat",
        &[OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_stat,
    )?;
    scalar(
        registry,
        "ts_stat",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_stat,
    )?;
    scalar(
        registry,
        "querytree",
        &[OID_TSQUERY],
        OID_TEXT,
        true,
        querytree,
    )?;
    scalar(
        registry,
        "tsq_mcontains",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_BOOL,
        true,
        tsq_mcontains,
    )?;
    scalar(
        registry,
        "tsq_mcontained",
        &[OID_TSQUERY, OID_TSQUERY],
        OID_BOOL,
        true,
        tsq_mcontained,
    )?;
    scalar(
        registry,
        "ts_rewrite",
        &[OID_TSQUERY, OID_TSQUERY, OID_TSQUERY],
        OID_TSQUERY,
        true,
        ts_rewrite,
    )?;
    scalar(
        registry,
        "ts_match_vq",
        &[OID_TSVECTOR, OID_TSQUERY],
        OID_BOOL,
        true,
        ts_match_vq,
    )?;
    scalar(
        registry,
        "ts_match_qv",
        &[OID_TSQUERY, OID_TSVECTOR],
        OID_BOOL,
        true,
        ts_match_qv,
    )?;
    scalar(
        registry,
        "ts_match_tt",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        ts_match_tt,
    )?;
    scalar(
        registry,
        "ts_match_tq",
        &[OID_TEXT, OID_TSQUERY],
        OID_BOOL,
        true,
        ts_match_tq,
    )?;
    scalar(
        registry,
        "ts_lexize",
        &[OID_REGDICTIONARY, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_lexize,
    )?;
    scalar(
        registry,
        "ts_lexize",
        &[OID_OID, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_lexize,
    )?;
    scalar(
        registry,
        "ts_parse",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_parse,
    )?;
    scalar(
        registry,
        "ts_parse",
        &[OID_OID, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_parse,
    )?;
    scalar(
        registry,
        "ts_token_type",
        &[OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_token_type,
    )?;
    scalar(
        registry,
        "ts_token_type",
        &[OID_OID],
        OID_TEXT_ARRAY,
        true,
        ts_token_type,
    )?;
    scalar(
        registry,
        "ts_debug",
        &[OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_debug,
    )?;
    scalar(
        registry,
        "ts_debug",
        &[rusty_types::oid::OID_REGCONFIG, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_debug,
    )?;
    scalar(
        registry,
        "ts_debug",
        &[OID_OID, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_debug,
    )?;
    scalar(
        registry,
        "ts_debug",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        ts_debug,
    )?;
    for (name, args, function) in [
        (
            "json_to_tsvector",
            &[OID_JSON][..],
            json_to_tsvector_default as crate::function::ScalarFn,
        ),
        (
            "json_to_tsvector",
            &[OID_TEXT, OID_JSON],
            json_to_tsvector_config,
        ),
        (
            "json_to_tsvector",
            &[OID_JSON, OID_TEXT_ARRAY],
            json_to_tsvector_filter,
        ),
        (
            "json_to_tsvector",
            &[OID_JSON, OID_JSONB],
            json_to_tsvector_filter,
        ),
        (
            "json_to_tsvector",
            &[OID_TEXT, OID_JSON, OID_TEXT_ARRAY],
            json_to_tsvector_config_filter,
        ),
        (
            "json_to_tsvector",
            &[OID_TEXT, OID_JSON, OID_JSONB],
            json_to_tsvector_config_filter,
        ),
        ("jsonb_to_tsvector", &[OID_JSONB], json_to_tsvector_default),
        (
            "jsonb_to_tsvector",
            &[OID_TEXT, OID_JSONB],
            json_to_tsvector_config,
        ),
        (
            "jsonb_to_tsvector",
            &[OID_JSONB, OID_TEXT_ARRAY],
            json_to_tsvector_filter,
        ),
        (
            "jsonb_to_tsvector",
            &[OID_JSONB, OID_JSONB],
            json_to_tsvector_filter,
        ),
        (
            "jsonb_to_tsvector",
            &[OID_TEXT, OID_JSONB, OID_TEXT_ARRAY],
            json_to_tsvector_config_filter,
        ),
        (
            "jsonb_to_tsvector",
            &[OID_TEXT, OID_JSONB, OID_JSONB],
            json_to_tsvector_config_filter,
        ),
    ] {
        scalar(registry, name, args, OID_TSVECTOR, true, function)?;
    }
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

/// Resolves the configuration used by one-argument text search functions from
/// `default_text_search_config`, falling back to `pg_catalog.simple`.
fn default_configuration_oid() -> Result<u32, FuncError> {
    let configured = crate::session_context::session_context()
        .and_then(|context| {
            context
                .setting("default_text_search_config")
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "pg_catalog.simple".to_owned());
    resolve_configuration_oid(&configured)
}

/// Looks up a text search configuration by OID.
fn configuration_from_oid(
    catalog: &TextSearchCatalog,
    oid: u32,
) -> Result<TextSearchConfiguration, FuncError> {
    configuration_by_oid_with(catalog, oid).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("text search configuration with OID {oid} does not exist"),
    })
}

/// Lexizes one token through the dictionary chain mapped to its token type.
///
/// Returns `None` when the token type has no mapping or every dictionary
/// rejects the token, and `Some(lexemes)` for the first dictionary that
/// produces a result (including an empty lexeme list for a stopword).
fn lexize_configuration_token(
    catalog: &TextSearchCatalog,
    configuration: &TextSearchConfiguration,
    token_type_id: i32,
    token: &str,
) -> Result<Option<Vec<String>>, FuncError> {
    let Some(dictionary_oids) = configuration.mappings.get(&token_type_id) else {
        return Ok(None);
    };
    for dictionary_oid in dictionary_oids {
        if let Some(lexemes) = lexize_oid_with(catalog, *dictionary_oid, token)? {
            return Ok(Some(lexemes));
        }
    }
    Ok(None)
}

/// Lexizes `document` with `configuration`'s parser and dictionary chains.
///
/// Returns the lexemes of each position-bearing token and the number of
/// positions consumed, including trailing stopwords.
fn lexize_document(
    catalog: &TextSearchCatalog,
    configuration: &TextSearchConfiguration,
    document: &str,
) -> Result<(Vec<(u32, Vec<String>)>, u32), FuncError> {
    let mut tokens = Vec::new();
    let mut position = 0u32;
    for (token_type_id, token) in default_parser_tokens(document) {
        let Some(lexemes) =
            lexize_configuration_token(catalog, configuration, token_type_id, &token)?
        else {
            continue;
        };
        position += 1;
        if !lexemes.is_empty() {
            tokens.push((position, lexemes));
        }
    }
    Ok((tokens, position))
}

/// Builds a tsvector from lexized tokens.
fn vector_from_tokens(tokens: Vec<(u32, Vec<String>)>) -> TsVector {
    let mut lexemes = Vec::new();
    for (position, words) in tokens {
        let position = u16::try_from(position)
            .unwrap_or(MAX_POSITION)
            .min(MAX_POSITION);
        for word in words {
            lexemes.push(TsLexeme {
                word,
                positions: vec![(position, Weight::D)],
            });
        }
    }
    TsVector::from_lexemes(lexemes)
}

/// Builds a tsvector for `document` using configuration `oid`.
fn to_tsvector_with_oid(oid: u32, document: &str) -> Result<TsVector, FuncError> {
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let (tokens, _) = lexize_document(&catalog, &configuration, document)?;
    Ok(vector_from_tokens(tokens))
}

/// `to_tsvector(text)`.
fn to_tsvector(args: &[Datum]) -> Result<Datum, FuncError> {
    let document = text_arg(args, 0)?;
    let oid = default_configuration_oid()?;
    Ok(Datum::TsVector(to_tsvector_with_oid(oid, document)?))
}

/// `to_tsvector(config, text)`.
fn to_tsvector_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let document = text_arg(args, 1)?;
    Ok(Datum::TsVector(to_tsvector_with_oid(oid, document)?))
}

/// Builds an AND query from lexized tokens.
fn and_query_from_tokens(tokens: Vec<(u32, Vec<String>)>) -> TsQuery {
    let mut query: Option<TsQuery> = None;
    for (_, words) in tokens {
        for word in words {
            let lexeme = TsQuery::Lexeme(TsQueryLexeme::new(word));
            query = Some(match query {
                None => lexeme,
                Some(left) => TsQuery::And(Box::new(left), Box::new(lexeme)),
            });
        }
    }
    query.unwrap_or(TsQuery::Empty)
}

/// Builds a phrase query from lexized tokens, preserving the distance left by
/// stopwords.
fn phrase_query_from_tokens(tokens: Vec<(u32, Vec<String>)>) -> TsQuery {
    let mut query: Option<(u32, TsQuery)> = None;
    for (position, words) in tokens {
        if words.is_empty() {
            continue;
        }
        let mut node: Option<TsQuery> = None;
        for word in words {
            let lexeme = TsQuery::Lexeme(TsQueryLexeme::new(word));
            node = Some(match node {
                None => lexeme,
                Some(left) => TsQuery::And(Box::new(left), Box::new(lexeme)),
            });
        }
        let Some(node) = node else {
            continue;
        };
        query = Some(match query {
            None => (position, node),
            Some((previous_position, left)) => {
                let distance = position.saturating_sub(previous_position).max(1);
                let distance = u16::try_from(distance).unwrap_or(u16::MAX);
                (
                    position,
                    TsQuery::Phrase {
                        distance,
                        left: Box::new(left),
                        right: Box::new(node),
                    },
                )
            }
        });
    }
    query.map_or(TsQuery::Empty, |(_, query)| query)
}

/// Result of lexizing a tsquery subtree.
struct MorphedQuery {
    /// The rewritten query, or `None` when the subtree only held stopwords.
    query: Option<TsQuery>,
    /// Position slots before the first lexeme, or the total width when empty.
    leading: u32,
    /// Position slots after the last lexeme, or the total width when empty.
    trailing: u32,
}

impl MorphedQuery {
    /// A subtree made only of stopwords occupying `width` positions.
    fn stopwords(width: u32) -> Self {
        Self {
            query: None,
            leading: width,
            trailing: width,
        }
    }
}

/// Lexizes one query lexeme into a query node, keeping its weights and prefix
/// flag.
fn lexeme_query_lexemes(lexeme: &TsQueryLexeme, words: &[String]) -> Option<TsQuery> {
    let mut query: Option<TsQuery> = None;
    for word in words {
        let mut template = lexeme.clone();
        template.word.clone_from(word);
        let node = TsQuery::Lexeme(template);
        query = Some(match query {
            None => node,
            Some(left) => TsQuery::And(Box::new(left), Box::new(node)),
        });
    }
    query
}

/// Combines two morphed subtrees with a boolean operator, dropping stopword
/// operands.
fn combine_morphed(
    left: MorphedQuery,
    right: MorphedQuery,
    combine: fn(TsQuery, TsQuery) -> TsQuery,
) -> MorphedQuery {
    match (left.query, right.query) {
        (Some(left_query), Some(right_query)) => MorphedQuery {
            query: Some(combine(left_query, right_query)),
            leading: left.leading,
            trailing: right.trailing,
        },
        (Some(query), None) => MorphedQuery {
            query: Some(query),
            leading: left.leading,
            trailing: left.trailing,
        },
        (None, Some(query)) => MorphedQuery {
            query: Some(query),
            leading: right.leading,
            trailing: right.trailing,
        },
        (None, None) => MorphedQuery::stopwords(left.leading.max(right.leading)),
    }
}

/// Rewrites a parsed tsquery by lexizing every operand with `configuration`.
fn morph_query(
    catalog: &TextSearchCatalog,
    configuration: &TextSearchConfiguration,
    query: &TsQuery,
) -> Result<MorphedQuery, FuncError> {
    match query {
        TsQuery::Empty => Ok(MorphedQuery::stopwords(0)),
        TsQuery::Lexeme(lexeme) => {
            let (tokens, consumed) = lexize_document(catalog, configuration, &lexeme.word)?;
            if tokens.is_empty() {
                return Ok(MorphedQuery::stopwords(consumed.max(1)));
            }
            let first = tokens.first().map_or(1, |(position, _)| *position);
            let last = tokens.last().map_or(first, |(position, _)| *position);
            let mut combined: Option<(u32, TsQuery)> = None;
            for (position, words) in tokens {
                let Some(node) = lexeme_query_lexemes(lexeme, &words) else {
                    continue;
                };
                combined = Some(match combined {
                    None => (position, node),
                    Some((previous_position, left)) => {
                        let distance = position.saturating_sub(previous_position).max(1);
                        let distance = u16::try_from(distance).unwrap_or(u16::MAX);
                        (
                            position,
                            TsQuery::Phrase {
                                distance,
                                left: Box::new(left),
                                right: Box::new(node),
                            },
                        )
                    }
                });
            }
            Ok(MorphedQuery {
                query: combined.map(|(_, query)| query),
                leading: first.saturating_sub(1),
                trailing: consumed.saturating_sub(last),
            })
        }
        TsQuery::And(left, right) => {
            let left = morph_query(catalog, configuration, left)?;
            let right = morph_query(catalog, configuration, right)?;
            Ok(combine_morphed(left, right, |left, right| {
                TsQuery::And(Box::new(left), Box::new(right))
            }))
        }
        TsQuery::Or(left, right) => {
            let left = morph_query(catalog, configuration, left)?;
            let right = morph_query(catalog, configuration, right)?;
            Ok(combine_morphed(left, right, |left, right| {
                TsQuery::Or(Box::new(left), Box::new(right))
            }))
        }
        TsQuery::Not(operand) => {
            let operand = morph_query(catalog, configuration, operand)?;
            Ok(MorphedQuery {
                query: operand.query.map(|query| TsQuery::Not(Box::new(query))),
                leading: operand.leading,
                trailing: operand.trailing,
            })
        }
        TsQuery::Phrase {
            distance,
            left,
            right,
        } => {
            let left = morph_query(catalog, configuration, left)?;
            let right = morph_query(catalog, configuration, right)?;
            let distance = u32::from(*distance);
            match (left.query, right.query) {
                (Some(left_query), Some(right_query)) => {
                    let total = left.trailing.saturating_add(distance).saturating_add(right.leading);
                    let total = total.max(1);
                    Ok(MorphedQuery {
                        query: Some(TsQuery::Phrase {
                            distance: u16::try_from(total).unwrap_or(u16::MAX),
                            left: Box::new(left_query),
                            right: Box::new(right_query),
                        }),
                        leading: left.leading,
                        trailing: right.trailing,
                    })
                }
                (Some(left_query), None) => Ok(MorphedQuery {
                    query: Some(left_query),
                    leading: left.leading,
                    trailing: left
                        .trailing
                        .saturating_add(distance)
                        .saturating_add(right.leading.saturating_sub(1)),
                }),
                (None, Some(right_query)) => Ok(MorphedQuery {
                    query: Some(right_query),
                    leading: right
                        .leading
                        .saturating_add(distance)
                        .saturating_add(left.leading.saturating_sub(1)),
                    trailing: right.trailing,
                }),
                (None, None) => {
                    let width = left
                        .leading
                        .saturating_add(distance)
                        .saturating_add(right.leading.saturating_sub(1))
                        .max(1);
                    Ok(MorphedQuery::stopwords(width))
                }
            }
        }
    }
}

/// Builds a tsquery for `text` using configuration `oid`.
fn to_tsquery_with_oid(oid: u32, text: &str) -> Result<TsQuery, FuncError> {
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let has_operators = text.chars().any(|character| {
        matches!(
            character,
            '&' | '|' | '!' | '<' | '>' | '(' | ')' | ':' | '*'
        )
    });
    if !has_operators {
        let (tokens, _) = lexize_document(&catalog, &configuration, text)?;
        return Ok(and_query_from_tokens(tokens));
    }
    let parsed =
        TsQuery::parse(text).map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let morphed = morph_query(&catalog, &configuration, &parsed)?;
    Ok(morphed.query.unwrap_or(TsQuery::Empty))
}

/// `to_tsquery(text)`.
fn to_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = default_configuration_oid()?;
    Ok(Datum::TsQuery(to_tsquery_with_oid(oid, text)?))
}

/// `to_tsquery(config, text)`.
fn to_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let text = text_arg(args, 1)?;
    Ok(Datum::TsQuery(to_tsquery_with_oid(oid, text)?))
}

/// Builds an AND tsquery for `text` using configuration `oid`.
fn plainto_tsquery_with_oid(oid: u32, text: &str) -> Result<TsQuery, FuncError> {
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let (tokens, _) = lexize_document(&catalog, &configuration, text)?;
    Ok(and_query_from_tokens(tokens))
}

/// `plainto_tsquery(text)`.
fn plainto_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = default_configuration_oid()?;
    Ok(Datum::TsQuery(plainto_tsquery_with_oid(oid, text)?))
}

/// `plainto_tsquery(config, text)`.
fn plainto_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let text = text_arg(args, 1)?;
    Ok(Datum::TsQuery(plainto_tsquery_with_oid(oid, text)?))
}

/// Builds a phrase tsquery for `text` using configuration `oid`.
fn phraseto_tsquery_with_oid(oid: u32, text: &str) -> Result<TsQuery, FuncError> {
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let (tokens, _) = lexize_document(&catalog, &configuration, text)?;
    Ok(phrase_query_from_tokens(tokens))
}

/// `phraseto_tsquery(text)`.
fn phraseto_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = default_configuration_oid()?;
    Ok(Datum::TsQuery(phraseto_tsquery_with_oid(oid, text)?))
}

/// `phraseto_tsquery(config, text)`.
fn phraseto_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let text = text_arg(args, 1)?;
    Ok(Datum::TsQuery(phraseto_tsquery_with_oid(oid, text)?))
}

/// One item recognized by the web-search query parser.
enum WebSearchItem {
    /// A plain word or quoted phrase.
    Term {
        /// Whether the term was prefixed with `-`.
        negated: bool,
        /// Tokens to lexize with the configuration.
        text: String,
    },
    /// The `or` keyword.
    Or,
}

/// Splits web-search input into terms and `or` operators.
fn scan_websearch(text: &str) -> Vec<WebSearchItem> {
    let characters: Vec<char> = text.chars().collect();
    let mut items = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if character.is_whitespace() {
            index += 1;
            continue;
        }
        if character == '"' {
            let start = index + 1;
            let mut end = start;
            while end < characters.len() && characters[end] != '"' {
                end += 1;
            }
            let content: String = characters[start..end].iter().collect();
            if !content.trim().is_empty() {
                items.push(WebSearchItem::Term {
                    negated: false,
                    text: content,
                });
            }
            index = if end < characters.len() { end + 1 } else { end };
            continue;
        }
        if character == '-' {
            let next = index + 1;
            if next < characters.len() && !characters[next].is_whitespace() {
                if characters[next] == '"' {
                    let start = next + 1;
                    let mut end = start;
                    while end < characters.len() && characters[end] != '"' {
                        end += 1;
                    }
                    let content: String = characters[start..end].iter().collect();
                    if !content.trim().is_empty() {
                        items.push(WebSearchItem::Term {
                            negated: true,
                            text: content,
                        });
                    }
                    index = if end < characters.len() { end + 1 } else { end };
                    continue;
                }
                let start = next;
                let mut end = start;
                while end < characters.len()
                    && (characters[end].is_alphanumeric() || characters[end] == '_')
                {
                    end += 1;
                }
                if end > start {
                    let word: String = characters[start..end].iter().collect();
                    items.push(WebSearchItem::Term {
                        negated: true,
                        text: word,
                    });
                    index = end;
                    continue;
                }
            }
            index += 1;
            continue;
        }
        if character.is_alphanumeric() || character == '_' {
            let start = index;
            let mut end = start;
            while end < characters.len()
                && (characters[end].is_alphanumeric() || characters[end] == '_')
            {
                end += 1;
            }
            let word: String = characters[start..end].iter().collect();
            if word.eq_ignore_ascii_case("or") {
                items.push(WebSearchItem::Or);
            } else {
                items.push(WebSearchItem::Term {
                    negated: false,
                    text: word,
                });
            }
            index = end;
            continue;
        }
        index += 1;
    }
    items
}

/// Builds a web-search tsquery for `text` using configuration `oid`.
fn websearch_to_tsquery_with_oid(oid: u32, text: &str) -> Result<TsQuery, FuncError> {
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let mut result: Option<TsQuery> = None;
    let mut clause: Option<TsQuery> = None;
    let items = scan_websearch(text);
    for item in items {
        match item {
            WebSearchItem::Or => {
                if let Some(current) = clause.take() {
                    result = Some(match result {
                        None => current,
                        Some(left) => TsQuery::Or(Box::new(left), Box::new(current)),
                    });
                }
            }
            WebSearchItem::Term { negated, text } => {
                let (tokens, _) = lexize_document(&catalog, &configuration, &text)?;
                let mut term = phrase_query_from_tokens(tokens);
                if negated {
                    if matches!(term, TsQuery::Empty) {
                        continue;
                    }
                    term = TsQuery::Not(Box::new(term));
                }
                if matches!(term, TsQuery::Empty) {
                    continue;
                }
                clause = Some(match clause {
                    None => term,
                    Some(left) => TsQuery::And(Box::new(left), Box::new(term)),
                });
            }
        }
    }
    if let Some(current) = clause {
        result = Some(match result {
            None => current,
            Some(left) => TsQuery::Or(Box::new(left), Box::new(current)),
        });
    }
    Ok(result.unwrap_or(TsQuery::Empty))
}

/// `websearch_to_tsquery(text)`.
fn websearch_to_tsquery(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = default_configuration_oid()?;
    Ok(Datum::TsQuery(websearch_to_tsquery_with_oid(oid, text)?))
}

/// `websearch_to_tsquery(config, text)`.
fn websearch_to_tsquery_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let text = text_arg(args, 1)?;
    Ok(Datum::TsQuery(websearch_to_tsquery_with_oid(oid, text)?))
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
    let weight = parse_weight_letter(text_arg(args, 1)?)?;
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

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Builds a phrase query with a distance.
fn phrase(args: &[Datum], distance: u16) -> Result<Datum, FuncError> {
    let left = tsquery_arg(args, 0)?;
    let right = tsquery_arg(args, 1)?;
    Ok(Datum::TsQuery(TsQuery::Phrase {
        distance,
        left: Box::new(left.clone()),
        right: Box::new(right.clone()),
    }))
}

/// `tsquery_phrase(left, right)`.
fn tsquery_phrase(args: &[Datum]) -> Result<Datum, FuncError> {
    phrase(args, 1)
}

/// `tsquery_phrase(left, right, distance)`.
fn tsquery_phrase_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    let distance = int_arg(args, 2)?;
    let distance = u16::try_from(distance)
        .ok()
        .filter(|distance| *distance > 0)
        .ok_or_else(|| FuncError::InvalidArgument("distance must be positive".into()))?;
    phrase(args, distance)
}

/// `tsvector_to_array(tsvector)`.
fn tsvector_to_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    Ok(Datum::Array(
        vector
            .lexemes()
            .iter()
            .map(|lexeme| Datum::Text(lexeme.word.clone()))
            .collect(),
    ))
}

/// `array_to_tsvector(text[])`.
fn array_to_tsvector(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = match args.first() {
        Some(Datum::Array(items)) => items,
        other => return Err(wrong_type("text[]", other)),
    };
    let mut words = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Datum::Text(text) => words.push(text.as_str()),
            Datum::Null => {
                return Err(FuncError::InvalidArgument(
                    "array must not contain nulls".into(),
                ));
            }
            other => return Err(wrong_type("text", Some(other))),
        }
    }
    Ok(Datum::TsVector(TsVector::from_words(&words)))
}

/// Applies a weight to every lexeme of a query.
fn query_with_weight(query: &TsQuery, weight: Weight) -> TsQuery {
    match query {
        TsQuery::Empty => TsQuery::Empty,
        TsQuery::Lexeme(lexeme) => TsQuery::Lexeme(TsQueryLexeme {
            word: lexeme.word.clone(),
            weights: vec![weight],
            prefix: lexeme.prefix,
        }),
        TsQuery::And(left, right) => TsQuery::And(
            Box::new(query_with_weight(left, weight)),
            Box::new(query_with_weight(right, weight)),
        ),
        TsQuery::Or(left, right) => TsQuery::Or(
            Box::new(query_with_weight(left, weight)),
            Box::new(query_with_weight(right, weight)),
        ),
        TsQuery::Not(operand) => TsQuery::Not(Box::new(query_with_weight(operand, weight))),
        TsQuery::Phrase {
            distance,
            left,
            right,
        } => TsQuery::Phrase {
            distance: *distance,
            left: Box::new(query_with_weight(left, weight)),
            right: Box::new(query_with_weight(right, weight)),
        },
    }
}

/// `setweight(tsquery, text)`.
fn setweight_query(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let weight = parse_weight_letter(text_arg(args, 1)?)?;
    Ok(Datum::TsQuery(query_with_weight(query, weight)))
}

/// Rebuilds a tsvector from its lexemes.
fn tsvector_from_lexemes(lexemes: &[TsLexeme]) -> Result<TsVector, FuncError> {
    let mut literal = String::new();
    for (index, lexeme) in lexemes.iter().enumerate() {
        if index != 0 {
            literal.push(' ');
        }
        literal.push('\'');
        for character in lexeme.word.chars() {
            if character == '\'' || character == '\\' {
                literal.push('\\');
            }
            literal.push(character);
        }
        literal.push('\'');
        if !lexeme.positions.is_empty() {
            literal.push(':');
            for (position_index, (position, weight)) in lexeme.positions.iter().enumerate() {
                if position_index != 0 {
                    literal.push(',');
                }
                literal.push_str(&position.to_string());
                if *weight != Weight::D {
                    literal.push(weight.as_char());
                }
            }
        }
    }
    TsVector::parse(&literal).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Parses a single weight letter, reporting PostgreSQL's error for an
/// unrecognized weight.
fn parse_weight_letter(text: &str) -> Result<Weight, FuncError> {
    let character = text.chars().next();
    match character.and_then(Weight::parse) {
        Some(weight) => Ok(weight),
        None => {
            let character = character.unwrap_or('\0');
            if character >= ' ' && character < '\u{7f}' {
                Err(FuncError::InvalidArgument(format!(
                    "unrecognized weight: \"{character}\""
                )))
            } else {
                Err(FuncError::InvalidArgument(format!(
                    "unrecognized weight: \"\\{:03o}\"",
                    character as u32
                )))
            }
        }
    }
}

/// `ts_filter(tsvector, "char"[])`.
fn ts_filter(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let items = match args.get(1) {
        Some(Datum::Array(items)) => items,
        other => return Err(wrong_type("\"char\"[]", other)),
    };
    let mut weights = [false; 4];
    for item in items {
        let weight = match item {
            Datum::Null => {
                return Err(FuncError::NullValueNotAllowed(
                    "weight array may not contain nulls".into(),
                ));
            }
            Datum::Text(text) => parse_weight_letter(text)?,
            other => return Err(wrong_type("\"char\"", Some(other))),
        };
        weights[match weight {
            Weight::A => 0,
            Weight::B => 1,
            Weight::C => 2,
            Weight::D => 3,
        }] = true;
    }
    let lexemes: Vec<TsLexeme> = vector
        .lexemes()
        .iter()
        .filter_map(|lexeme| {
            if lexeme.positions.is_empty() {
                return None;
            }
            let positions: Vec<(u16, Weight)> = lexeme
                .positions
                .iter()
                .copied()
                .filter(|(_, weight)| {
                    weights[match weight {
                        Weight::A => 0,
                        Weight::B => 1,
                        Weight::C => 2,
                        Weight::D => 3,
                    }]
                })
                .collect();
            if positions.is_empty() {
                None
            } else {
                Some(TsLexeme {
                    word: lexeme.word.clone(),
                    positions,
                })
            }
        })
        .collect();
    Ok(Datum::TsVector(TsVector::from_lexemes(lexemes)))
}

/// `ts_stat(text)` and `ts_stat(text, text)`: recognized but not implemented
/// because it would execute a SQL query and return a set of records.
fn ts_stat(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("ts_stat is not supported".into()))
}

/// `ts_delete(tsvector, text)`.
fn ts_delete(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let word = text_arg(args, 1)?;
    let remaining: Vec<TsLexeme> = vector
        .lexemes()
        .iter()
        .filter(|lexeme| lexeme.word != word)
        .cloned()
        .collect();
    Ok(Datum::TsVector(tsvector_from_lexemes(&remaining)?))
}

/// `ts_rank_cd(tsvector, tsquery)`: recognized but not implemented.
fn ts_rank_cd(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("ts_rank_cd is not supported".into()))
}

/// Removes negated terms from a query, like PostgreSQL's `clean_NOT`.
///
/// A removed term makes an `OR` disappear entirely, while `AND` and phrase
/// nodes keep their surviving operand.
fn indexable_query(query: &TsQuery) -> Option<TsQuery> {
    match query {
        TsQuery::Empty => Some(TsQuery::Empty),
        TsQuery::Lexeme(lexeme) => Some(TsQuery::Lexeme(lexeme.clone())),
        TsQuery::Not(_) => None,
        TsQuery::And(left, right) => match (indexable_query(left), indexable_query(right)) {
            (None, None) => None,
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (Some(left), Some(right)) => Some(TsQuery::And(Box::new(left), Box::new(right))),
        },
        TsQuery::Or(left, right) => Some(TsQuery::Or(
            Box::new(indexable_query(left)?),
            Box::new(indexable_query(right)?),
        )),
        TsQuery::Phrase {
            distance,
            left,
            right,
        } => match (indexable_query(left), indexable_query(right)) {
            (None, None) => None,
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (Some(left), Some(right)) => Some(TsQuery::Phrase {
                distance: *distance,
                left: Box::new(left),
                right: Box::new(right),
            }),
        },
    }
}

/// `querytree(tsquery)`: the indexable portion of a query.
///
/// PostgreSQL returns the empty string for an empty query and `T` when no
/// positive term remains.
fn querytree(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    if query.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    match indexable_query(query) {
        Some(clean) => Ok(Datum::Text(clean.to_string())),
        None => Ok(Datum::Text("T".to_owned())),
    }
}

/// Collects the distinct lexeme words of a query into `output`.
fn collect_query_words(query: &TsQuery, output: &mut std::collections::BTreeSet<String>) {
    match query {
        TsQuery::Empty => {}
        TsQuery::Lexeme(lexeme) => {
            output.insert(lexeme.word.clone());
        }
        TsQuery::And(left, right) | TsQuery::Or(left, right) => {
            collect_query_words(left, output);
            collect_query_words(right, output);
        }
        TsQuery::Not(operand) => collect_query_words(operand, output),
        TsQuery::Phrase { left, right, .. } => {
            collect_query_words(left, output);
            collect_query_words(right, output);
        }
    }
}

/// `tsq_mcontains(query, ex)`: whether all lexeme words of `ex` occur in
/// `query`.
fn tsq_mcontains(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let ex = tsquery_arg(args, 1)?;
    let mut query_words = std::collections::BTreeSet::new();
    let mut ex_words = std::collections::BTreeSet::new();
    collect_query_words(query, &mut query_words);
    collect_query_words(ex, &mut ex_words);
    Ok(Datum::Bool(
        ex_words.iter().all(|word| query_words.contains(word)),
    ))
}

/// `tsq_mcontained(query, ex)`: whether all lexeme words of `query` occur in
/// `ex`.
fn tsq_mcontained(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let ex = tsquery_arg(args, 1)?;
    let mut query_words = std::collections::BTreeSet::new();
    let mut ex_words = std::collections::BTreeSet::new();
    collect_query_words(query, &mut query_words);
    collect_query_words(ex, &mut ex_words);
    Ok(Datum::Bool(
        query_words.iter().all(|word| ex_words.contains(word)),
    ))
}

/// Compares two query trees for equality, ignoring lexeme weights and prefix
/// flags, matching PostgreSQL's `QTNEq`.
fn queries_equal(left: &TsQuery, right: &TsQuery) -> bool {
    match (left, right) {
        (TsQuery::Empty, TsQuery::Empty) => true,
        (TsQuery::Lexeme(a), TsQuery::Lexeme(b)) => a.word == b.word,
        (TsQuery::And(a, b), TsQuery::And(c, d)) | (TsQuery::Or(a, b), TsQuery::Or(c, d)) => {
            queries_equal(a, c) && queries_equal(b, d)
        }
        (TsQuery::Not(a), TsQuery::Not(b)) => queries_equal(a, b),
        (
            TsQuery::Phrase {
                distance: a,
                left: b,
                right: c,
            },
            TsQuery::Phrase {
                distance: x,
                left: y,
                right: z,
            },
        ) => a == x && queries_equal(b, y) && queries_equal(c, z),
        _ => false,
    }
}

/// Flattens nested `AND` or `OR` nodes of the same kind into `output`.
fn flatten_query<'a>(query: &'a TsQuery, is_and: bool, output: &mut Vec<&'a TsQuery>) {
    match query {
        TsQuery::And(left, right) if is_and => {
            flatten_query(left, is_and, output);
            flatten_query(right, is_and, output);
        }
        TsQuery::Or(left, right) if !is_and => {
            flatten_query(left, is_and, output);
            flatten_query(right, is_and, output);
        }
        other => output.push(other),
    }
}

/// Combines flattened operands with `AND` or `OR`, returning `None` when
/// there are no operands.
fn combine_query_parts(parts: Vec<TsQuery>, is_and: bool) -> Option<TsQuery> {
    let mut iter = parts.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |left, right| {
        if is_and {
            TsQuery::And(Box::new(left), Box::new(right))
        } else {
            TsQuery::Or(Box::new(left), Box::new(right))
        }
    }))
}

/// Rewrites one query tree node, returning `None` when the node is deleted.
fn rewrite_query_node(node: &TsQuery, target: &TsQuery, substitute: &TsQuery) -> Option<TsQuery> {
    if queries_equal(node, target) {
        return if substitute.is_empty() {
            None
        } else {
            Some(substitute.clone())
        };
    }
    match node {
        TsQuery::Empty => Some(TsQuery::Empty),
        TsQuery::Lexeme(_) => Some(node.clone()),
        TsQuery::Not(operand) => rewrite_query_node(operand, target, substitute)
            .map(|inner| TsQuery::Not(Box::new(inner))),
        TsQuery::Phrase {
            distance,
            left,
            right,
        } => {
            let new_left = rewrite_query_node(left, target, substitute);
            let new_right = rewrite_query_node(right, target, substitute);
            match (new_left, new_right) {
                (None, None) => None,
                (Some(left), None) => Some(left),
                (None, Some(right)) => Some(right),
                (Some(left), Some(right)) => Some(TsQuery::Phrase {
                    distance: *distance,
                    left: Box::new(left),
                    right: Box::new(right),
                }),
            }
        }
        TsQuery::And(left, right) => {
            rewrite_binary_query(node, left, right, true, target, substitute)
        }
        TsQuery::Or(left, right) => {
            rewrite_binary_query(node, left, right, false, target, substitute)
        }
    }
}

/// Rewrites an `AND`/`OR` node, supporting replacement of a subset of its
/// flattened operands.
fn rewrite_binary_query(
    node: &TsQuery,
    left: &TsQuery,
    right: &TsQuery,
    is_and: bool,
    target: &TsQuery,
    substitute: &TsQuery,
) -> Option<TsQuery> {
    let target_is_same_op = if is_and {
        matches!(target, TsQuery::And(_, _))
    } else {
        matches!(target, TsQuery::Or(_, _))
    };
    if target_is_same_op {
        let mut node_parts = Vec::new();
        let mut target_parts = Vec::new();
        flatten_query(node, is_and, &mut node_parts);
        flatten_query(target, is_and, &mut target_parts);
        if target_parts.len() <= node_parts.len() {
            let mut matched = vec![false; node_parts.len()];
            let all_match = target_parts.iter().all(|wanted| {
                let found = node_parts
                    .iter()
                    .enumerate()
                    .position(|(index, candidate)| {
                        !matched[index] && queries_equal(candidate, wanted)
                    });
                if let Some(index) = found {
                    matched[index] = true;
                    true
                } else {
                    false
                }
            });
            if all_match {
                let mut parts = Vec::new();
                for (index, part) in node_parts.iter().enumerate() {
                    if matched[index] {
                        continue;
                    }
                    if let Some(rewritten) = rewrite_query_node(part, target, substitute) {
                        parts.push(rewritten);
                    }
                }
                if !substitute.is_empty() {
                    parts.push(substitute.clone());
                }
                return combine_query_parts(parts, is_and);
            }
        }
    }
    let new_left = rewrite_query_node(left, target, substitute);
    let new_right = rewrite_query_node(right, target, substitute);
    match (new_left, new_right) {
        (None, None) => None,
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (Some(left), Some(right)) => Some(if is_and {
            TsQuery::And(Box::new(left), Box::new(right))
        } else {
            TsQuery::Or(Box::new(left), Box::new(right))
        }),
    }
}

/// `ts_rewrite(query, target, substitute)`.
fn ts_rewrite(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let target = tsquery_arg(args, 1)?;
    let substitute = tsquery_arg(args, 2)?;
    if query.is_empty() || target.is_empty() {
        return Ok(Datum::TsQuery(query.clone()));
    }
    let rewritten = rewrite_query_node(query, target, substitute).unwrap_or(TsQuery::Empty);
    Ok(Datum::TsQuery(rewritten))
}

/// `ts_match_vq(tsvector, tsquery)`.
fn ts_match_vq(args: &[Datum]) -> Result<Datum, FuncError> {
    let vector = tsvector_arg(args, 0)?;
    let query = tsquery_arg(args, 1)?;
    Ok(Datum::Bool(query.matches(vector)))
}

/// `ts_match_qv(tsquery, tsvector)`.
fn ts_match_qv(args: &[Datum]) -> Result<Datum, FuncError> {
    let query = tsquery_arg(args, 0)?;
    let vector = tsvector_arg(args, 1)?;
    Ok(Datum::Bool(query.matches(vector)))
}

/// `ts_match_tt(text, text)`: `to_tsvector` of the document matched against
/// the second text interpreted as a tsquery.
fn ts_match_tt(args: &[Datum]) -> Result<Datum, FuncError> {
    let document = text_arg(args, 0)?;
    let query_text = text_arg(args, 1)?;
    let vector = build_vector(&simple_words(document, &[]))?;
    let query = parse_query(query_text).map_err(|_| FuncError::Runtime {
        sqlstate: "42601",
        message: format!("syntax error in tsquery: \"{query_text}\""),
    })?;
    Ok(Datum::Bool(query.matches(&vector)))
}

/// `ts_match_tq(text, tsquery)`.
fn ts_match_tq(args: &[Datum]) -> Result<Datum, FuncError> {
    let document = text_arg(args, 0)?;
    let query = tsquery_arg(args, 1)?;
    let vector = build_vector(&simple_words(document, &[]))?;
    Ok(Datum::Bool(query.matches(&vector)))
}

/// Formats one composite text-search row.
fn text_search_row(fields: &[Datum]) -> Datum {
    Datum::Text(rusty_types::composite::format(fields))
}

/// Resolves a dictionary name to its OID, reporting `42704` when unknown.
fn resolve_dictionary_oid(name: &str) -> Result<u32, FuncError> {
    let catalog = text_search_catalog();
    resolve_dictionary_name_with(&catalog, name).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("text search dictionary \"{name}\" does not exist"),
    })
}

/// Extracts a dictionary OID or name from an argument.
fn dictionary_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(name)) => match name.trim().parse::<u32>() {
            Ok(oid) => Ok(oid),
            Err(_) => resolve_dictionary_oid(name),
        },
        other => Err(wrong_type("regdictionary", other)),
    }
}

/// Resolves a parser name to its OID.
fn resolve_parser_oid(name: &str) -> Result<u32, FuncError> {
    let catalog = text_search_catalog();
    resolve_parser_name_with(&catalog, name).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("text search parser \"{name}\" does not exist"),
    })
}

/// Extracts a parser OID or name from an argument.
fn parser_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(name)) => match name.trim().parse::<u32>() {
            Ok(oid) => Ok(oid),
            Err(_) => resolve_parser_oid(name),
        },
        other => Err(wrong_type("oid", other)),
    }
}

/// Resolves a configuration name to its OID.
fn resolve_configuration_oid(name: &str) -> Result<u32, FuncError> {
    if let Ok(oid) = name.trim().parse::<u32>() {
        return Ok(oid);
    }
    let catalog = text_search_catalog();
    resolve_configuration_name_with(&catalog, name).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("text search configuration \"{name}\" does not exist"),
    })
}

/// Extracts a configuration OID or name from an argument.
fn configuration_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(name)) => match name.trim().parse::<u32>() {
            Ok(oid) => Ok(oid),
            Err(_) => resolve_configuration_oid(name),
        },
        other => Err(wrong_type("regconfig", other)),
    }
}

/// `ts_lexize(regdictionary, text)`.
fn ts_lexize(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = dictionary_arg(args, 0)?;
    let token = text_arg(args, 1)?;
    let catalog = text_search_catalog();
    let dictionary = dictionary_by_oid_with(&catalog, oid).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("cache lookup failed for text search dictionary {oid}"),
    })?;
    match lexize(&dictionary, token) {
        None => Ok(Datum::Null),
        Some(lexemes) => Ok(Datum::Array(
            lexemes.into_iter().map(Datum::Text).collect(),
        )),
    }
}

/// `ts_parse(parser, document)`.
fn ts_parse(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = parser_arg(args, 0)?;
    let document = text_arg(args, 1)?;
    let catalog = text_search_catalog();
    if parser_by_oid_with(&catalog, oid).is_none() {
        return Err(FuncError::Runtime {
            sqlstate: "42704",
            message: format!("cache lookup failed for text search parser {oid}"),
        });
    }
    let rows = default_parser_tokens(document)
        .into_iter()
        .map(|(tokid, token)| {
            text_search_row(&[Datum::Int4(tokid), Datum::Text(token)])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `ts_token_type(parser)`.
fn ts_token_type(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = parser_arg(args, 0)?;
    let catalog = text_search_catalog();
    if parser_by_oid_with(&catalog, oid).is_none() {
        return Err(FuncError::Runtime {
            sqlstate: "42704",
            message: format!("cache lookup failed for text search parser {oid}"),
        });
    }
    let rows = DEFAULT_TOKEN_TYPES
        .iter()
        .map(|entry| {
            text_search_row(&[
                Datum::Int4(entry.id),
                Datum::Text(entry.alias.to_owned()),
                Datum::Text(entry.description.to_owned()),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `ts_debug(config, document)` and `ts_debug(document)`.
fn ts_debug(args: &[Datum]) -> Result<Datum, FuncError> {
    let (configuration_oid, document) = if args.len() >= 2 {
        (configuration_arg(args, 0)?, text_arg(args, 1)?)
    } else {
        (default_configuration_oid()?, text_arg(args, 0)?)
    };
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, configuration_oid)?;
    let tokens = default_parser_tokens(document);
    let mut rows = Vec::with_capacity(tokens.len());
    for (tokid, token) in tokens {
        let entry = token_type(tokid);
        let alias = entry.map_or("", |entry| entry.alias);
        let description = entry.map_or("", |entry| entry.description);
        let dictionary_oids: Vec<u32> = configuration
            .mappings
            .get(&tokid)
            .cloned()
            .unwrap_or_default();
        let dictionary_names: Vec<String> = dictionary_oids
            .iter()
            .map(|oid| dictionary_name(*oid).unwrap_or_else(|| oid.to_string()))
            .collect();
        let mut selected: Option<(String, Option<Vec<String>>)> = None;
        for oid in &dictionary_oids {
            let name = dictionary_name(*oid).unwrap_or_else(|| oid.to_string());
            let lexemes = lexize_oid_with(&catalog, *oid, &token)?;
            if lexemes.is_some() {
                selected = Some((name, lexemes));
                break;
            }
            if selected.is_none() && oid == dictionary_oids.first().unwrap_or(oid) {
                selected = Some((name, lexemes));
            }
        }
        let (dictionary, lexemes) = match selected {
            Some((name, lexemes)) => (Datum::Text(name), lexemes),
            None => (Datum::Null, None),
        };
        let lexemes = match lexemes {
            Some(lexemes) => Datum::Array(lexemes.into_iter().map(Datum::Text).collect()),
            None => Datum::Null,
        };
        let dictionaries = Datum::Array(
            dictionary_names
                .into_iter()
                .map(Datum::Text)
                .collect(),
        );
        rows.push(text_search_row(&[
            Datum::Text(alias.to_owned()),
            Datum::Text(description.to_owned()),
            Datum::Text(token),
            dictionaries,
            dictionary,
            lexemes,
        ]));
    }
    Ok(Datum::Array(rows))
}

/// Categories selected by a `json_to_tsvector` filter.
#[derive(Clone, Copy)]
struct JsonFilter {
    string: bool,
    numeric: bool,
    boolean: bool,
    key: bool,
}

impl JsonFilter {
    /// Filter including every JSON token category.
    const ALL: Self = Self {
        string: true,
        numeric: true,
        boolean: true,
        key: true,
    };

    /// Parses a filter from a `text[]` or JSON array of strings.
    fn parse(value: &Datum) -> Result<Self, FuncError> {
        let mut filter = Self {
            string: false,
            numeric: false,
            boolean: false,
            key: false,
        };
        match value {
            Datum::Array(items) => {
                for item in items {
                    match item {
                        Datum::Text(token) => filter.apply_token(token)?,
                        other => return Err(wrong_type("text", Some(other))),
                    }
                }
            }
            Datum::Json(text) | Datum::Jsonb(text) => {
                let parsed = JsonValue::parse(text)
                    .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
                let JsonValue::Array(items) = parsed else {
                    return Err(FuncError::InvalidArgument(
                        "filter must be a JSON array of strings".into(),
                    ));
                };
                for item in items {
                    match item {
                        JsonValue::String(token) => filter.apply_token(&token)?,
                        _ => {
                            return Err(FuncError::InvalidArgument(
                                "filter must be a JSON array of strings".into(),
                            ));
                        }
                    }
                }
            }
            other => return Err(wrong_type("text[]", Some(other))),
        }
        Ok(filter)
    }

    /// Applies one filter keyword.
    fn apply_token(&mut self, token: &str) -> Result<(), FuncError> {
        match token.to_ascii_lowercase().as_str() {
            "string" => self.string = true,
            "numeric" => self.numeric = true,
            "boolean" => self.boolean = true,
            "key" => self.key = true,
            "all" => *self = Self::ALL,
            _ => {
                return Err(FuncError::InvalidArgument(format!(
                    "unrecognized value in filter: \"{token}\""
                )));
            }
        }
        Ok(())
    }
}

/// Collects the tokenizable words of a JSON value according to `filter`.
fn collect_json_words(value: &JsonValue, filter: JsonFilter, words: &mut Vec<String>) {
    match value {
        JsonValue::Null => {}
        JsonValue::Bool(flag) => {
            if filter.boolean {
                words.extend(simple_words(if *flag { "true" } else { "false" }, &[]));
            }
        }
        JsonValue::Number(number) => {
            if filter.numeric {
                words.extend(simple_words(number, &[]));
            }
        }
        JsonValue::String(text) => {
            if filter.string {
                words.extend(simple_words(text, &[]));
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                collect_json_words(item, filter, words);
            }
        }
        JsonValue::Object(entries) => {
            for (key, item) in entries {
                if filter.key {
                    words.extend(simple_words(key, &[]));
                }
                collect_json_words(item, filter, words);
            }
        }
    }
}

/// Lexizes pre-split words while keeping a continuous position counter.
fn lexize_words(
    catalog: &TextSearchCatalog,
    configuration: &TextSearchConfiguration,
    words: &[String],
) -> Result<Vec<(u32, Vec<String>)>, FuncError> {
    let mut tokens = Vec::new();
    let mut position = 0u32;
    for word in words {
        for (token_type_id, token) in default_parser_tokens(word) {
            let Some(lexemes) =
                lexize_configuration_token(catalog, configuration, token_type_id, &token)?
            else {
                continue;
            };
            position += 1;
            if !lexemes.is_empty() {
                tokens.push((position, lexemes));
            }
        }
    }
    Ok(tokens)
}

/// Shared implementation of the `json_to_tsvector`/`jsonb_to_tsvector`
/// overloads.
fn json_to_tsvector_value(
    oid: u32,
    value: &Datum,
    filter: JsonFilter,
) -> Result<Datum, FuncError> {
    let text = match value {
        Datum::Json(text) | Datum::Jsonb(text) => text,
        other => return Err(wrong_type("json", Some(other))),
    };
    let parsed =
        JsonValue::parse(text).map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let mut words = Vec::new();
    collect_json_words(&parsed, filter, &mut words);
    let catalog = text_search_catalog();
    let configuration = configuration_from_oid(&catalog, oid)?;
    let tokens = lexize_words(&catalog, &configuration, &words)?;
    Ok(Datum::TsVector(vector_from_tokens(tokens)))
}

/// `json_to_tsvector(document)` and `jsonb_to_tsvector(document)`.
fn json_to_tsvector_default(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().ok_or_else(|| wrong_type("json", None))?;
    let oid = default_configuration_oid()?;
    json_to_tsvector_value(oid, value, JsonFilter::ALL)
}

/// `json_to_tsvector(config, document)` and `jsonb_to_tsvector(config,
/// document)`.
fn json_to_tsvector_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let value = args.get(1).ok_or_else(|| wrong_type("json", None))?;
    json_to_tsvector_value(oid, value, JsonFilter::ALL)
}

/// `json_to_tsvector(document, filter)` and `jsonb_to_tsvector(document,
/// filter)`.
fn json_to_tsvector_filter(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().ok_or_else(|| wrong_type("json", None))?;
    let filter = args.get(1).ok_or_else(|| wrong_type("text[]", None))?;
    let oid = default_configuration_oid()?;
    json_to_tsvector_value(oid, value, JsonFilter::parse(filter)?)
}

/// `json_to_tsvector(config, document, filter)` and
/// `jsonb_to_tsvector(config, document, filter)`.
fn json_to_tsvector_config_filter(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = configuration_arg(args, 0)?;
    let value = args.get(1).ok_or_else(|| wrong_type("json", None))?;
    let filter = args.get(2).ok_or_else(|| wrong_type("text[]", None))?;
    json_to_tsvector_value(oid, value, JsonFilter::parse(filter)?)
}
