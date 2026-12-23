//! XML functions.

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_TEXT, OID_XML};
use rusty_types::xml::{Xml, xmlparse_document};

use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers XML constructors, predicates and stubs.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(registry, "xmlparse", &[OID_TEXT], OID_XML, true, xmlparse)?;
    scalar(
        registry,
        "xml_is_well_formed",
        &[OID_TEXT],
        OID_BOOL,
        true,
        is_well_formed,
    )?;
    scalar(
        registry,
        "xml_is_well_formed_document",
        &[OID_TEXT],
        OID_BOOL,
        true,
        is_well_formed_document,
    )?;
    scalar(
        registry,
        "xml_is_well_formed_content",
        &[OID_TEXT],
        OID_BOOL,
        true,
        is_well_formed_content,
    )?;
    scalar(registry, "xmlconcat", &[OID_ANY], OID_XML, false, xmlconcat)?;
    scalar(
        registry,
        "xpath",
        &[OID_TEXT, OID_XML],
        OID_TEXT_ARRAY,
        true,
        xpath,
    )?;
    Ok(())
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected text, got {}", value.type_name()),
            None => "missing text argument".to_owned(),
        })),
    }
}

/// `xmlparse(document text)`.
fn xmlparse(args: &[Datum]) -> Result<Datum, FuncError> {
    xmlparse_document(text_arg(args, 0)?)
        .map(Datum::Xml)
        .map_err(|error| FuncError::InvalidArgument(format!("invalid XML document: {error}")))
}

/// `xml_is_well_formed(text)`.
fn is_well_formed(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(Xml::parse(text_arg(args, 0)?).is_ok()))
}

/// `xml_is_well_formed_document(text)`.
fn is_well_formed_document(args: &[Datum]) -> Result<Datum, FuncError> {
    is_well_formed(args)
}

/// `xml_is_well_formed_content(text)`.
///
/// Content is validated by wrapping it in a synthetic root element, so
/// multiple top-level nodes and character data are accepted.
fn is_well_formed_content(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let wrapped = format!("<root>{text}</root>");
    Ok(Datum::Bool(Xml::parse(&wrapped).is_ok()))
}

/// `xmlconcat(...)`: recognized but not implemented.
fn xmlconcat(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("xmlconcat is not supported".into()))
}

/// `xpath(text, xml)`: recognized but not implemented.
fn xpath(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("xpath is not supported".into()))
}
