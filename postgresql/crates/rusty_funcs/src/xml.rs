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
    for (args, function) in [
        (
            &[OID_TEXT, OID_XML][..],
            xpath_exists as crate::function::ScalarFn,
        ),
        (&[OID_XML, OID_TEXT], xpath_exists_swapped),
        (
            &[OID_TEXT, OID_XML, OID_TEXT_ARRAY],
            xpath_exists_namespaces,
        ),
        (
            &[OID_XML, OID_TEXT, OID_TEXT_ARRAY],
            xpath_exists_namespaces_swapped,
        ),
    ] {
        scalar(registry, "xpath_exists", args, OID_BOOL, true, function)?;
    }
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

/// A lightweight element node used by the minimal XPath existence check.
struct XPathElement {
    name: String,
    parent: Option<usize>,
    attributes: Vec<String>,
}

/// One step of a simple XPath expression.
enum XPathStep {
    Element(String),
    Wildcard,
    Attribute(String),
    AnyAttribute,
}

/// `xpath_exists(text, xml)`.
///
/// This is a deliberately small XPath subset rather than a full XPath engine.
/// It supports location paths made of element names, `*`, `@name`, `@*`,
/// root-relative `/` steps and descendant `//` steps (for example `/root/a`,
/// `//a`, `//a/b`, `//a/@id`). Predicates, functions such as `text()` and
/// namespace-aware matching are rejected as unsupported.
fn xpath_exists(args: &[Datum]) -> Result<Datum, FuncError> {
    xpath_exists_at(args, 0, 1)
}

/// `xpath_exists(xml, text)`: alternate argument order accepted for callers
/// that put the document first.
fn xpath_exists_swapped(args: &[Datum]) -> Result<Datum, FuncError> {
    xpath_exists_at(args, 1, 0)
}

/// Evaluates `xpath_exists` with the path and document at given indexes.
fn xpath_exists_at(
    args: &[Datum],
    path_index: usize,
    xml_index: usize,
) -> Result<Datum, FuncError> {
    let path = text_arg(args, path_index)?;
    let document = xml_text_arg(args, xml_index)?;
    let exists = evaluate_xpath_exists(path, document)?;
    Ok(Datum::Bool(exists))
}

/// `xpath_exists(text, xml, text[])`.
///
/// Namespace mappings are accepted for signature compatibility but the
/// minimal matcher compares element names literally, so prefixes must appear
/// as written in the XML document.
fn xpath_exists_namespaces(args: &[Datum]) -> Result<Datum, FuncError> {
    validate_namespaces(args)?;
    xpath_exists_at(args, 0, 1)
}

/// `xpath_exists(xml, text, text[])`: alternate argument order.
fn xpath_exists_namespaces_swapped(args: &[Datum]) -> Result<Datum, FuncError> {
    validate_namespaces(args)?;
    xpath_exists_at(args, 1, 0)
}

/// Validates the namespace mapping array argument.
fn validate_namespaces(args: &[Datum]) -> Result<(), FuncError> {
    match args.get(2) {
        Some(Datum::Array(_)) | Some(Datum::Null) => Ok(()),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected text[], got {}", value.type_name()),
            None => "missing text[] argument".to_owned(),
        })),
    }
}

/// Extracts an XML argument as text.
fn xml_text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Xml(value)) => Ok(value.as_str()),
        Some(Datum::Text(value)) => Ok(value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected xml, got {}", value.type_name()),
            None => "missing xml argument".to_owned(),
        })),
    }
}

/// Evaluates the supported XPath subset for existence.
fn evaluate_xpath_exists(path: &str, document: &str) -> Result<bool, FuncError> {
    let steps = parse_xpath_steps(path)?;
    let nodes = parse_xpath_elements(document);
    let (attribute, element_steps) = match steps.last() {
        Some((descendant, XPathStep::Attribute(name))) => (
            Some((*descendant, XPathStep::Attribute(name.clone()))),
            &steps[..steps.len() - 1],
        ),
        Some((descendant, XPathStep::AnyAttribute)) => (
            Some((*descendant, XPathStep::AnyAttribute)),
            &steps[..steps.len() - 1],
        ),
        _ => (None, &steps[..]),
    };

    let candidates = if element_steps.is_empty() {
        if attribute
            .as_ref()
            .is_some_and(|(descendant, _)| *descendant)
        {
            (0..nodes.len()).collect()
        } else {
            (0..nodes.len())
                .filter(|&index| nodes[index].parent.is_none())
                .collect()
        }
    } else {
        match_xpath_elements(&nodes, element_steps)
    };

    match attribute {
        None => Ok(!candidates.is_empty()),
        Some((_, XPathStep::Attribute(name))) => Ok(candidates
            .iter()
            .any(|&index| nodes[index].attributes.iter().any(|a| a == &name))),
        Some((_, XPathStep::AnyAttribute)) => Ok(candidates
            .iter()
            .any(|&index| !nodes[index].attributes.is_empty())),
        Some(_) => Ok(false),
    }
}

/// Parses simple XPath steps, recording whether each step uses `//`.
fn parse_xpath_steps(path: &str) -> Result<Vec<(bool, XPathStep)>, FuncError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(FuncError::InvalidArgument(
            "empty XPath expression".to_owned(),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut steps = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let mut slashes = 0;
        while index < bytes.len() && bytes[index] == b'/' {
            slashes += 1;
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let start = index;
        while index < bytes.len() && bytes[index] != b'/' {
            index += 1;
        }
        let segment = &trimmed[start..index];
        if segment == "." {
            continue;
        }
        if segment.contains('[') || segment.contains('(') {
            return Err(FuncError::Unsupported(format!(
                "XPath expression {path:?} is not supported"
            )));
        }
        let step = if segment == "*" {
            XPathStep::Wildcard
        } else if segment == "@*" {
            XPathStep::AnyAttribute
        } else if let Some(name) = segment.strip_prefix('@') {
            if name.is_empty() {
                return Err(FuncError::InvalidArgument(format!(
                    "invalid XPath expression {path:?}"
                )));
            }
            XPathStep::Attribute(name.to_owned())
        } else if segment.is_empty() {
            continue;
        } else {
            XPathStep::Element(segment.to_owned())
        };
        steps.push((slashes >= 2, step));
    }
    if steps.is_empty() {
        return Err(FuncError::InvalidArgument(format!(
            "invalid XPath expression {path:?}"
        )));
    }
    for (index, (_, step)) in steps.iter().enumerate() {
        if index + 1 < steps.len()
            && matches!(step, XPathStep::Attribute(_) | XPathStep::AnyAttribute)
        {
            return Err(FuncError::Unsupported(format!(
                "XPath expression {path:?} is not supported"
            )));
        }
    }
    Ok(steps)
}

/// Matches an element step against a node.
fn xpath_step_matches(node: &XPathElement, step: &XPathStep) -> bool {
    match step {
        XPathStep::Element(name) => node.name == *name,
        XPathStep::Wildcard => true,
        XPathStep::Attribute(_) | XPathStep::AnyAttribute => false,
    }
}

/// Returns whether `index` is a strict descendant of `ancestor`.
fn is_descendant(nodes: &[XPathElement], ancestor: usize, mut index: usize) -> bool {
    while let Some(parent) = nodes[index].parent {
        if parent == ancestor {
            return true;
        }
        index = parent;
    }
    false
}

/// Evaluates the element steps and returns the matching node indexes.
fn match_xpath_elements(nodes: &[XPathElement], steps: &[(bool, XPathStep)]) -> Vec<usize> {
    let mut current: Vec<usize> = Vec::new();
    for (step_index, (descendant, step)) in steps.iter().enumerate() {
        let mut next = Vec::new();
        if step_index == 0 {
            for (index, node) in nodes.iter().enumerate() {
                let base_matches = if *descendant {
                    true
                } else {
                    node.parent.is_none()
                };
                if base_matches && xpath_step_matches(node, step) {
                    next.push(index);
                }
            }
        } else if *descendant {
            for &parent in &current {
                for (index, node) in nodes.iter().enumerate() {
                    if is_descendant(nodes, parent, index) && xpath_step_matches(node, step) {
                        next.push(index);
                    }
                }
            }
        } else {
            for &parent in &current {
                for (index, node) in nodes.iter().enumerate() {
                    if node.parent == Some(parent) && xpath_step_matches(node, step) {
                        next.push(index);
                    }
                }
            }
        }
        if next.is_empty() {
            return Vec::new();
        }
        current = next;
    }
    current
}

/// Scans XML text into a flat list of elements with parent links and attribute
/// names, skipping comments, CDATA, processing instructions and declarations.
fn parse_xpath_elements(xml: &str) -> Vec<XPathElement> {
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut index = 0;
    let mut stack: Vec<usize> = Vec::new();
    let mut nodes: Vec<XPathElement> = Vec::new();
    while index < len {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        let rest = &xml[index..];
        if rest.starts_with("<!--") {
            match rest[4..].find("-->") {
                Some(end) => index += 4 + end + 3,
                None => break,
            }
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            match rest[9..].find("]]>") {
                Some(end) => index += 9 + end + 3,
                None => break,
            }
            continue;
        }
        if rest.starts_with("<?") {
            match rest[2..].find("?>") {
                Some(end) => index += 2 + end + 2,
                None => break,
            }
            continue;
        }
        if rest.starts_with("<!") {
            index = skip_xml_declaration(bytes, index + 2);
            continue;
        }
        if rest.starts_with("</") {
            match rest[2..].find('>') {
                Some(end) => index += 2 + end + 1,
                None => break,
            }
            stack.pop();
            continue;
        }
        let mut cursor = index + 1;
        let name_start = cursor;
        while cursor < len
            && !is_xml_space(bytes[cursor])
            && bytes[cursor] != b'/'
            && bytes[cursor] != b'>'
        {
            cursor += 1;
        }
        let name = xml[name_start..cursor].to_owned();
        let mut attributes = Vec::new();
        let mut self_closing = false;
        while cursor < len {
            while cursor < len && is_xml_space(bytes[cursor]) {
                cursor += 1;
            }
            if cursor >= len {
                break;
            }
            if bytes[cursor] == b'>' {
                cursor += 1;
                break;
            }
            if bytes[cursor] == b'/' {
                self_closing = true;
                cursor += 1;
                if cursor < len && bytes[cursor] == b'>' {
                    cursor += 1;
                }
                break;
            }
            let attr_start = cursor;
            while cursor < len
                && !is_xml_space(bytes[cursor])
                && bytes[cursor] != b'='
                && bytes[cursor] != b'>'
                && bytes[cursor] != b'/'
            {
                cursor += 1;
            }
            if cursor == attr_start {
                cursor += 1;
                continue;
            }
            let attr_name = xml[attr_start..cursor].to_owned();
            while cursor < len && is_xml_space(bytes[cursor]) {
                cursor += 1;
            }
            if cursor < len && bytes[cursor] == b'=' {
                cursor += 1;
                while cursor < len && is_xml_space(bytes[cursor]) {
                    cursor += 1;
                }
                if cursor < len && (bytes[cursor] == b'"' || bytes[cursor] == b'\'') {
                    let quote = bytes[cursor];
                    cursor += 1;
                    while cursor < len && bytes[cursor] != quote {
                        cursor += 1;
                    }
                    if cursor < len {
                        cursor += 1;
                    }
                } else {
                    while cursor < len && !is_xml_space(bytes[cursor]) && bytes[cursor] != b'>' {
                        cursor += 1;
                    }
                }
            }
            attributes.push(attr_name);
        }
        if !name.is_empty() {
            let parent = stack.last().copied();
            let node_index = nodes.len();
            nodes.push(XPathElement {
                name,
                parent,
                attributes,
            });
            if !self_closing {
                stack.push(node_index);
            }
        }
        index = cursor;
    }
    nodes
}

/// Returns whether a byte is XML whitespace.
fn is_xml_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// Skips an XML declaration or DOCTYPE, respecting quotes and an internal
/// subset in square brackets.
fn skip_xml_declaration(bytes: &[u8], mut index: usize) -> usize {
    let mut brackets = 0i32;
    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' => {
                let quote = bytes[index];
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
            }
            b'[' => brackets += 1,
            b']' => brackets -= 1,
            b'>' if brackets <= 0 => return index + 1,
            _ => {}
        }
        index += 1;
    }
    index
}
