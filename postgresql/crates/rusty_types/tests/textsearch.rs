//! Integration tests for tsvector, tsquery, and their Datum forms.

use rusty_types::datum::Datum;
use rusty_types::oid;
use rusty_types::tsquery::{
    TsQuery, TsQueryLexeme, phraseto_tsquery, plainto_tsquery, plainto_tsquery_with_stopwords,
    simple_words, to_tsquery,
};
use rusty_types::tsvector::{TsVector, Weight};
use rusty_types::xml::Xml;

#[test]
fn tsvector_parses_positions_and_weights() {
    let vector = TsVector::parse("fat:1A cat:2,3B").unwrap();
    assert_eq!(vector.length(), 2);
    assert_eq!(vector.lexemes()[0].word, "cat");
    assert_eq!(vector.lexemes()[1].word, "fat");
    assert_eq!(vector.to_string(), "'cat':2,3B 'fat':1A");
}

#[test]
fn tsvector_roundtrips_quoted_words() {
    let vector = TsVector::parse("'fat cat':1 'quote\\'d':2").unwrap();
    let text = vector.to_string();
    assert_eq!(TsVector::parse(&text).unwrap(), vector);
}

#[test]
fn tsvector_deduplicates_and_sorts_positions() {
    let vector = TsVector::parse("cat:3,1,2,2").unwrap();
    assert_eq!(
        vector.lexemes()[0].positions,
        vec![(1, Weight::D), (2, Weight::D), (3, Weight::D)]
    );
    assert_eq!(vector.to_string(), "'cat':1,2,3");
}

#[test]
fn tsvector_merges_duplicate_lexemes() {
    let vector = TsVector::parse("cat:2 cat:1A").unwrap();
    assert_eq!(vector.length(), 1);
    assert_eq!(
        vector.lexemes()[0].positions,
        vec![(1, Weight::A), (2, Weight::D)]
    );
}

#[test]
fn tsvector_position_limit() {
    let positions = (1..=300)
        .map(|position| position.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let vector = TsVector::parse(&format!("cat:{positions}")).unwrap();
    assert_eq!(vector.lexemes()[0].positions.len(), 256);
    assert_eq!(vector.lexemes()[0].positions[255].0, 256);
}

#[test]
fn tsvector_rejects_invalid_positions() {
    assert!(TsVector::parse("cat:0").is_err());
    assert!(TsVector::parse("cat:16384").is_err());
    assert!(TsVector::parse("cat:").is_err());
    assert!(TsVector::parse("'unterminated").is_err());
}

#[test]
fn tsvector_from_words_concat_strip_length() {
    let left = TsVector::from_words(&["a", "b"]);
    assert_eq!(left.length(), 2);
    assert_eq!(left.to_string(), "'a' 'b'");
    let positioned = TsVector::parse("a:1 b:5").unwrap();
    let right = TsVector::parse("c:2").unwrap();
    assert_eq!(positioned.concat(&right).to_string(), "'a':1 'b':5 'c':7");
    assert_eq!(positioned.concat(&right).strip().to_string(), "'a' 'b' 'c'");
}

#[test]
fn tsvector_setweight() {
    let vector = TsVector::parse("a:1 b:2").unwrap();
    assert_eq!(vector.setweight(Weight::A).to_string(), "'a':1A 'b':2A");
    let empty = TsVector::from_words(&["a"]);
    assert_eq!(empty.setweight(Weight::B), empty);
}

#[test]
fn tsquery_parse_display_basics() {
    assert_eq!(
        TsQuery::parse("fat & cat").unwrap().to_string(),
        "'fat' & 'cat'"
    );
    assert_eq!(TsQuery::parse("!dog").unwrap().to_string(), "!'dog'");
    assert_eq!(TsQuery::parse("a | b").unwrap().to_string(), "'a' | 'b'");
    assert_eq!(
        TsQuery::parse("foo <-> bar").unwrap().to_string(),
        "'foo' <-> 'bar'"
    );
    assert_eq!(
        TsQuery::parse("foo <2> bar").unwrap().to_string(),
        "'foo' <2> 'bar'"
    );
    assert!(TsQuery::parse("").unwrap().is_empty());
}

#[test]
fn tsquery_parenthesization() {
    assert_eq!(
        TsQuery::parse("(a | b) & c").unwrap().to_string(),
        "('a' | 'b') & 'c'"
    );
    assert_eq!(
        TsQuery::parse("a & (b | c)").unwrap().to_string(),
        "'a' & ('b' | 'c')"
    );
    assert_eq!(
        TsQuery::parse("!(a & b)").unwrap().to_string(),
        "!('a' & 'b')"
    );
    assert_eq!(
        TsQuery::parse("a <-> (b <-> c)").unwrap().to_string(),
        "'a' <-> ('b' <-> 'c')"
    );
}

#[test]
fn tsquery_weights_and_prefix() {
    let query = TsQuery::parse("foo:BA*").unwrap();
    assert_eq!(query.to_string(), "'foo':AB*");
    let TsQuery::Lexeme(TsQueryLexeme {
        weights, prefix, ..
    }) = &query
    else {
        panic!("expected a lexeme");
    };
    assert_eq!(weights, &[Weight::A, Weight::B]);
    assert!(*prefix);
}

#[test]
fn tsquery_roundtrips() {
    for text in [
        "'fat' & 'cat'",
        "!'dog'",
        "'a' | 'b' & 'c'",
        "('a' | 'b') & 'c'",
        "'foo' <-> 'bar'",
        "'foo' <2> 'bar'",
        "'foo':AB*",
        "'quote''d'",
    ] {
        let query = TsQuery::parse(text).unwrap();
        assert_eq!(TsQuery::parse(&query.to_string()).unwrap(), query, "{text}");
    }
}

#[test]
fn tsquery_boolean_matching() {
    let vector = TsVector::parse("cat:1A dog:2B").unwrap();
    assert!(TsQuery::parse("cat & dog").unwrap().matches(&vector));
    assert!(!TsQuery::parse("cat & bird").unwrap().matches(&vector));
    assert!(TsQuery::parse("cat | bird").unwrap().matches(&vector));
    assert!(TsQuery::parse("!bird").unwrap().matches(&vector));
    assert!(!TsQuery::parse("!cat").unwrap().matches(&vector));
    assert!(!TsQuery::parse("").unwrap().matches(&vector));
}

#[test]
fn tsquery_weight_matching() {
    let vector = TsVector::parse("cat:1A dog:2B").unwrap();
    assert!(TsQuery::parse("cat:A").unwrap().matches(&vector));
    assert!(!TsQuery::parse("cat:B").unwrap().matches(&vector));
    assert!(TsQuery::parse("dog:B").unwrap().matches(&vector));
    assert!(!TsQuery::parse("dog:D").unwrap().matches(&vector));
}

#[test]
fn tsquery_phrase_matching() {
    let vector = TsVector::parse("a:1 b:2 c:4").unwrap();
    assert!(TsQuery::parse("a <-> b").unwrap().matches(&vector));
    assert!(!TsQuery::parse("a <-> c").unwrap().matches(&vector));
    assert!(TsQuery::parse("a <2> b").unwrap().matches(&vector));
    assert!(!TsQuery::parse("a <2> c").unwrap().matches(&vector));
    assert!(TsQuery::parse("a <3> c").unwrap().matches(&vector));
    assert!(TsQuery::parse("a <2> b <2> c").unwrap().matches(&vector));
    assert!(!TsQuery::parse("a <-> b <-> c").unwrap().matches(&vector));
}

#[test]
fn tsquery_prefix_and_not_phrase() {
    let vector = TsVector::parse("cat:1 dog:2").unwrap();
    assert!(TsQuery::parse("ca:*").unwrap().matches(&vector));
    assert!(!TsQuery::parse("ra:*").unwrap().matches(&vector));
    assert!(
        TsQuery::parse("cat & !(dog <-> cat)")
            .unwrap()
            .matches(&vector)
    );
}

#[test]
fn tsquery_conversion_helpers() {
    assert_eq!(plainto_tsquery("Fat, cat!").to_string(), "'fat' & 'cat'");
    assert_eq!(phraseto_tsquery("Fat cat").to_string(), "'fat' <-> 'cat'");
    assert_eq!(
        to_tsquery("Fat & Cat").unwrap().to_string(),
        "'fat' & 'cat'"
    );
    assert_eq!(to_tsquery("fat cat").unwrap().to_string(), "'fat' & 'cat'");
    assert_eq!(
        plainto_tsquery_with_stopwords("the fat cat", &["the"]).to_string(),
        "'fat' & 'cat'"
    );
    assert_eq!(simple_words("The fat-cat!", &["the"]), ["fat", "cat"]);
}

#[test]
fn textsearch_datums() {
    let vector = Datum::TsVector(TsVector::from_words(&["cat"]));
    assert_eq!(vector.to_string(), "'cat'");
    assert_eq!(vector.type_oid(), oid::OID_TSVECTOR);
    assert_eq!(vector.type_name(), "tsvector");
    let query = Datum::TsQuery(plainto_tsquery("fat cat"));
    assert_eq!(query.to_string(), "'fat' & 'cat'");
    assert_eq!(query.type_oid(), oid::OID_TSQUERY);
    let xml = Datum::Xml(Xml::parse("<a/>").unwrap());
    assert_eq!(xml.to_string(), "<a/>");
    assert_eq!(xml.type_oid(), oid::OID_XML);
    assert_eq!(xml.type_name(), "xml");
}
