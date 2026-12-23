//! Integration tests for ranges and multiranges.

use rusty_types::datetime::{Date, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid;
use rusty_types::range::{
    Bound, DateRange, Int4Multirange, Int4Range, MultirangeDatum, NumericRange, RangeDatum,
    TimestampRange,
};

fn int4(text: &str) -> Int4Range {
    text.parse().unwrap()
}

#[test]
fn range_parse_display_roundtrips() {
    for text in ["[1,3)", "(,5]", "[1,3]", "(1,)", "[-5,-1)", "[1,1]"] {
        let range = int4(text);
        assert_eq!(range.to_string(), text, "roundtrip {text}");
        assert_eq!(int4(&range.to_string()), range);
    }
}

#[test]
fn range_parse_empty() {
    for text in ["empty", "[1,1)", "(1,1]", "(1,1)"] {
        let range = int4(text);
        assert!(range.is_empty(), "{text} should be empty");
        assert_eq!(range.to_string(), "empty");
    }
}

#[test]
fn range_canonicalization() {
    let range = int4("(5,3]");
    assert!(range.is_empty());
    let canonical = range.canonical();
    assert!(canonical.is_empty());
    assert_eq!(canonical.to_string(), "empty");
    assert_eq!(int4("[1,1]").canonical(), int4("[1,1]"));
}

#[test]
fn range_constructors_and_bounds() {
    let range = Int4Range::new(Bound::Included(1), Bound::Excluded(4));
    assert_eq!(range.to_string(), "[1,4)");
    assert_eq!(range.lower_bound(), &Bound::Included(1));
    assert_eq!(range.upper_bound(), &Bound::Excluded(4));
    assert_eq!(Int4Range::singleton(7).to_string(), "[7,7]");
    assert_eq!(Int4Range::unbounded().to_string(), "(,)");
}

#[test]
fn range_contains_value() {
    let range = int4("[1,5)");
    assert!(range.contains(&1));
    assert!(range.contains(&4));
    assert!(!range.contains(&5));
    let exclusive = int4("(1,5]");
    assert!(!exclusive.contains(&1));
    assert!(exclusive.contains(&5));
    assert!(!int4("empty").contains(&1));
}

#[test]
fn range_contains_range() {
    let outer = int4("[1,5)");
    assert!(outer.contains_range(&int4("[2,4]")));
    assert!(outer.contains_range(&int4("[1,5)")));
    assert!(!outer.contains_range(&int4("[1,5]")));
    assert!(outer.contains_range(&int4("empty")));
    assert!(!int4("empty").contains_range(&int4("[2,4]")));
}

#[test]
fn range_overlaps() {
    assert!(int4("[1,3]").overlaps(&int4("[3,5]")));
    assert!(!int4("[1,3)").overlaps(&int4("[3,5)")));
    assert!(int4("[1,5)").overlaps(&int4("[2,3)")));
    assert!(!int4("empty").overlaps(&int4("[1,2)")));
}

#[test]
fn range_strictly_left_and_right() {
    assert!(int4("[1,2)").strictly_left_of(&int4("[2,3)")));
    assert!(int4("[1,2]").strictly_left_of(&int4("(2,3)")));
    assert!(!int4("[1,2]").strictly_left_of(&int4("[2,3)")));
    assert!(int4("[3,4)").strictly_right_of(&int4("[1,2)")));
    assert!(int4("[2,3)").strictly_right_of(&int4("[1,2)")));
    assert!(!int4("[2,3)").strictly_right_of(&int4("[1,3)")));
}

#[test]
fn range_adjacency() {
    assert!(int4("[1,3)").adjacent_to(&int4("[3,5)")));
    assert!(int4("[1,3]").adjacent_to(&int4("(3,5]")));
    assert!(!int4("[1,3)").adjacent_to(&int4("(3,5)")));
    assert!(!int4("[1,3]").adjacent_to(&int4("[3,5]")));
    assert!(!int4("[1,3)").adjacent_to(&int4("[4,5)")));
}

#[test]
fn range_union() {
    assert_eq!(int4("[1,3)").union(&int4("[3,5)")).unwrap(), int4("[1,5)"));
    assert_eq!(int4("[1,3]").union(&int4("[2,5)")).unwrap(), int4("[1,5)"));
    assert_eq!(int4("[1,2)").union(&int4("[3,4)")), None);
    assert_eq!(int4("empty").union(&int4("[1,2)")), Some(int4("[1,2)")));
}

#[test]
fn range_intersection() {
    assert_eq!(
        int4("[1,5)").intersection(&int4("[3,7)")),
        Some(int4("[3,5)"))
    );
    assert_eq!(int4("[1,2)").intersection(&int4("[2,3)")), None);
    assert_eq!(int4("[1,2)").intersection(&int4("empty")), None);
}

#[test]
fn range_difference() {
    assert_eq!(
        int4("[1,10]").difference(&int4("[3,5]")),
        (Some(int4("[1,3)")), Some(int4("(5,10]")))
    );
    assert_eq!(
        int4("[1,10]").difference(&int4("[3,5)")),
        (Some(int4("[1,3)")), Some(int4("[5,10]")))
    );
    assert_eq!(int4("[1,10]").difference(&int4("[1,10]")), (None, None));
    assert_eq!(
        int4("[1,10]").difference(&int4("[20,30]")),
        (Some(int4("[1,10]")), None)
    );
    assert_eq!(
        int4("[1,10]").difference(&int4("empty")),
        (Some(int4("[1,10]")), None)
    );
}

#[test]
fn multirange_normalizes_and_merges() {
    let mut multirange = Int4Multirange::new();
    multirange.add(int4("[5,7)"));
    multirange.add(int4("[1,3)"));
    multirange.add(int4("[3,5)"));
    assert_eq!(multirange.len(), 1);
    assert_eq!(multirange.to_string(), "{[1,7)}");
    multirange.add(int4("[10,12)"));
    assert_eq!(multirange.to_string(), "{[1,7),[10,12)}");
    multirange.add(int4("empty"));
    assert_eq!(multirange.len(), 2);
}

#[test]
fn multirange_contains_and_overlaps() {
    let multirange: Int4Multirange = "{[1,3),[5,7)}".parse().unwrap();
    assert!(multirange.contains(&1));
    assert!(!multirange.contains(&4));
    assert!(multirange.contains_range(&int4("[5,6]")));
    assert!(!multirange.contains_range(&int4("[3,5]")));
    assert!(multirange.overlaps(&"{[2,6)}".parse().unwrap()));
    assert!(!multirange.overlaps(&"{[8,9)}".parse().unwrap()));
}

#[test]
fn multirange_set_operations() {
    let left: Int4Multirange = "{[1,5),[10,20)}".parse().unwrap();
    let right: Int4Multirange = "{[3,12)}".parse().unwrap();
    assert_eq!(left.union(&right).to_string(), "{[1,20)}");
    assert_eq!(left.intersection(&right).to_string(), "{[3,5),[10,12)}");
    assert_eq!(left.difference(&right).to_string(), "{[1,3),[12,20)}");
    assert_eq!(left.difference(&left).to_string(), "{}");
}

#[test]
fn multirange_iteration_and_empty() {
    let multirange: Int4Multirange = "{[1,3),[5,7)}".parse().unwrap();
    let collected: Vec<String> = multirange.iter().map(ToString::to_string).collect();
    assert_eq!(collected, ["[1,3)", "[5,7)"]);
    assert!(Int4Multirange::new().is_empty());
    assert_eq!(Int4Multirange::new().to_string(), "{}");
    assert_eq!(
        "{}".parse::<Int4Multirange>().unwrap(),
        Int4Multirange::new()
    );
}

#[test]
fn range_parse_numeric() {
    let range: NumericRange = "[1.5,2.50)".parse().unwrap();
    assert_eq!(range.to_string(), "[1.5,2.50)");
    assert!(range.contains(&"1.75".parse::<Numeric>().unwrap()));
    assert!(!range.contains(&"2.5".parse::<Numeric>().unwrap()));
}

#[test]
fn range_parse_date() {
    let range: DateRange = "[2024-01-01,2024-02-01)".parse().unwrap();
    assert_eq!(range.to_string(), "[2024-01-01,2024-02-01)");
    assert!(range.contains(&Date::from_ymd(2024, 1, 31).unwrap()));
    assert!(!range.contains(&Date::from_ymd(2024, 2, 1).unwrap()));
}

#[test]
fn range_parse_timestamp() {
    let range: TimestampRange = "[\"2024-01-01 00:00:00\",\"2024-01-02 00:00:00\")"
        .parse()
        .unwrap();
    assert_eq!(
        range.to_string(),
        "[\"2024-01-01 00:00:00\",\"2024-01-02 00:00:00\")"
    );
    assert!(range.contains(&"2024-01-01 12:00:00".parse::<Timestamp>().unwrap()));
}

#[test]
fn range_rejects_invalid_text() {
    assert!("[1,2".parse::<Int4Range>().is_err());
    assert!("1,2)".parse::<Int4Range>().is_err());
    assert!("[1]".parse::<Int4Range>().is_err());
    assert!("[a,b)".parse::<Int4Range>().is_err());
    assert!(r#"[1,"x"]"#.parse::<Int4Range>().is_err());
}

#[test]
fn datum_range_and_multirange() {
    let range = Datum::Range(Box::new(RangeDatum::Int4(int4("[1,3)"))));
    assert_eq!(range.to_string(), "[1,3)");
    assert_eq!(range.type_oid(), oid::OID_INT4RANGE);
    assert_eq!(range.type_name(), "int4range");

    let multirange = Datum::Multirange(Box::new(MultirangeDatum::Int4(
        "{[1,3),[5,7)}".parse().unwrap(),
    )));
    assert_eq!(multirange.to_string(), "{[1,3),[5,7)}");
    assert_eq!(multirange.type_oid(), oid::OID_INT4MULTIRANGE);
    assert_eq!(multirange.type_name(), "int4multirange");
}
