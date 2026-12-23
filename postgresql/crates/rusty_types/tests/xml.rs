//! Integration tests for the XML well-formedness validator.

use rusty_types::datum::Datum;
use rusty_types::oid;
use rusty_types::xml::{
    MAX_ENTITY_EXPANSIONS, Xml, normalize_attribute_value, xml_is_well_formed, xmlparse_document,
};

const DOCUMENT: &str = r#"<?xml version="1.0"?>
<root a="1" b='two'>
  text &amp; more
  <child/>
  <!-- comment -->
  <![CDATA[<raw> & stuff]]>
  <?target data?>
  <nested><leaf>value</leaf></nested>
</root>
<!-- trailing -->"#;

#[test]
fn xml_parses_document() {
    let xml = Xml::parse(DOCUMENT).unwrap();
    assert_eq!(xml.as_str(), DOCUMENT);
    assert_eq!(xml.to_string(), DOCUMENT);
    assert_eq!(xml.into_string(), DOCUMENT);
}

#[test]
fn xml_accepts_entities() {
    assert!(xml_is_well_formed(
        r#"<r a="&lt;&gt;&quot;&apos;&amp;&#65;&#x41;">&#65;&#x41;</r>"#
    ));
    assert!(xml_is_well_formed("<r>&#128512;</r>"));
}

#[test]
fn xml_rejects_unknown_or_bad_entities() {
    assert!(!xml_is_well_formed("<r>&unknown;</r>"));
    assert!(!xml_is_well_formed("<r>&amp</r>"));
    assert!(!xml_is_well_formed("<r>&#0;</r>"));
    assert!(!xml_is_well_formed("<r>&#xZZ;</r>"));
}

#[test]
fn xml_rejects_unbalanced_tags() {
    assert!(!xml_is_well_formed("<root>"));
    assert!(!xml_is_well_formed("<root></other>"));
    assert!(!xml_is_well_formed("<root><child></root></child>"));
    assert!(!xml_is_well_formed("<root><</root>"));
    assert!(!xml_is_well_formed("<root></root"));
}

#[test]
fn xml_rejects_bad_attributes() {
    assert!(!xml_is_well_formed("<root a=1/>"));
    assert!(!xml_is_well_formed(r#"<root a="1" a="2"/>"#));
    assert!(!xml_is_well_formed(r#"<root a="<"/>"#));
    assert!(!xml_is_well_formed(r#"<root a="unterminated/>"#));
}

#[test]
fn xml_rejects_bad_comments_and_cdata() {
    assert!(!xml_is_well_formed("<root><!-- a -- b --></root>"));
    assert!(!xml_is_well_formed("<root><!-- unterminated </root>"));
    assert!(!xml_is_well_formed("<root><![CDATA[x]]>"));
    assert!(!xml_is_well_formed("<root><![CDATA[x]></root>"));
}

#[test]
fn xml_requires_one_root() {
    assert!(!xml_is_well_formed(""));
    assert!(!xml_is_well_formed("hello<a/>"));
    assert!(!xml_is_well_formed("<a/><b/>"));
    assert!(!xml_is_well_formed("<a/>trailing"));
    assert!(xml_is_well_formed(
        "  <!-- before --> <a/> <!-- after -->  "
    ));
    assert!(xml_is_well_formed("<a/>"));
}

#[test]
fn xml_rejects_misplaced_declaration() {
    assert!(!xml_is_well_formed("<root><?xml version=\"1.0\"?></root>"));
}

#[test]
fn xml_error_reports_position() {
    let error = Xml::parse("<root></other>").unwrap_err();
    assert!(error.position > 0);
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn xml_constructor_helpers() {
    let xml = xmlparse_document("<a><b/></a>").unwrap();
    assert_eq!(xml.to_string(), "<a><b/></a>");
    assert!(xmlparse_document("<a>").is_err());
}

#[test]
fn xml_attribute_value_normalization() {
    assert_eq!(normalize_attribute_value("a\r\nb\tc\nd"), "a b c d");
    assert_eq!(normalize_attribute_value("a  b"), "a  b");
    assert!(xml_is_well_formed("<r a=\"x&#10;y\"/>"));
}

#[test]
fn xml_namespaces_declared() {
    assert!(xml_is_well_formed(
        r#"<root xmlns="urn" xmlns:a="urn:a"><a:child a:x="1"/></root>"#
    ));
    assert!(xml_is_well_formed(
        r#"<root xmlns:a="urn:a"><child a:x="1"/></root>"#
    ));
}

#[test]
fn xml_namespaces_undeclared_prefix() {
    assert!(!xml_is_well_formed("<root><a:child/></root>"));
    assert!(!xml_is_well_formed(r#"<root a:x="1"/>"#));
    assert!(!xml_is_well_formed(
        r#"<root xmlns:a="urn"><b:child/></root>"#
    ));
}

#[test]
fn xml_namespace_scope_is_lexical() {
    assert!(!xml_is_well_formed(
        r#"<root><a:child xmlns:a="urn"/><a:sibling/></root>"#
    ));
    assert!(xml_is_well_formed(
        r#"<root><a:child xmlns:a="urn"><a:grand/></a:child></root>"#
    ));
}

#[test]
fn xml_entity_expansion_limit() {
    let allowed = format!("<r>{}</r>", "&amp;".repeat(MAX_ENTITY_EXPANSIONS));
    assert!(xml_is_well_formed(&allowed));
    let too_many = format!("<r>{}</r>", "&amp;".repeat(MAX_ENTITY_EXPANSIONS + 1));
    assert!(!xml_is_well_formed(&too_many));
}

#[test]
fn xml_cdata_and_pi_handling() {
    assert!(xml_is_well_formed(
        "<r><![CDATA[<x>&amp;]]><?target data?></r>"
    ));
    assert!(!xml_is_well_formed("<r><![CDATA[x]></r>"));
}

#[test]
fn xml_datum_display_and_jsonb() {
    let datum = Datum::Xml(Xml::parse("<a>text</a>").unwrap());
    assert_eq!(datum.to_string(), "<a>text</a>");
    assert_eq!(datum.type_oid(), oid::OID_XML);
    assert_eq!(datum.type_name(), "xml");
    assert_eq!(datum.to_jsonb().unwrap().to_string(), "\"<a>text</a>\"");
}
