//! Enum, domain and relation helpers with caller-provided catalog hooks.
//!
//! The function registry stores only function definitions, so catalog lookups
//! for enum and domain types are installed process-wide by the embedding
//! server through [`set_enum_type_resolver`] and
//! [`set_domain_type_resolver`]. Relation name resolution (`regclass`) uses
//! the per-thread hook installed through [`set_relation_oid_resolver`], since
//! the engine thread and each session thread can hold different catalogs.
//! Without a resolver, enum helpers report SQLSTATE `42704`, domains behave as
//! unconstrained domains over the value's own type, and only well-known catalog
//! relation names resolve.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use rusty_types::catalog::{DomainType, EnumType};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_TEXT;

use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry, scalar};

/// Resolves a relation name to its OID using the server's live catalog.
pub type RelationOidResolver = Arc<dyn Fn(&str) -> Option<u32> + Send + Sync>;

/// Resolves a value to the enum type that defines its labels.
pub type EnumTypeResolver = fn(&Datum) -> Option<EnumType>;

/// Resolves a value to the domain type that constrains it.
pub type DomainTypeResolver = fn(&Datum) -> Option<DomainType>;

/// Installed enum resolver.
static ENUM_RESOLVER: Mutex<Option<EnumTypeResolver>> = Mutex::new(None);

/// Installed domain resolver.
static DOMAIN_RESOLVER: Mutex<Option<DomainTypeResolver>> = Mutex::new(None);

thread_local! {
    /// Per-thread relation name resolver used by `regclass` casts and helpers.
    static RELATION_OID_RESOLVER: RefCell<Option<RelationOidResolver>> =
        const { RefCell::new(None) };
}

/// Installs the relation name resolver used when converting text to `regclass`.
///
/// The resolver is per-thread. Passing `None` restores the built-in mapping of
/// well-known PostgreSQL catalog relation names.
pub fn set_relation_oid_resolver(resolver: Option<RelationOidResolver>) {
    RELATION_OID_RESOLVER.with(|slot| *slot.borrow_mut() = resolver);
}

/// Looks up a relation name through the installed resolver, if any.
pub(crate) fn lookup_relation_oid(name: &str) -> Option<u32> {
    RELATION_OID_RESOLVER.with(|slot| {
        let borrowed = slot.borrow();
        borrowed.as_ref().and_then(|resolver| resolver(name))
    })
}

/// Installs the enum type resolver used by `enum_first`, `enum_last` and
/// `enum_range`.
///
/// Passing `None` restores the default, which reports an unknown enum type.
pub fn set_enum_type_resolver(resolver: Option<EnumTypeResolver>) {
    let mut slot = ENUM_RESOLVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = resolver;
}

/// Installs the domain resolver used by `domain_checks`.
///
/// Passing `None` restores the default, which treats every value as belonging
/// to an unconstrained domain over its own type.
pub fn set_domain_type_resolver(resolver: Option<DomainTypeResolver>) {
    let mut slot = DOMAIN_RESOLVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = resolver;
}

/// Registers enum and domain helpers.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "enum_first",
        &[OID_ANY],
        OID_TEXT,
        true,
        enum_first,
    )?;
    scalar(registry, "enum_last", &[OID_ANY], OID_TEXT, true, enum_last)?;
    scalar(
        registry,
        "enum_range",
        &[OID_ANY],
        OID_TEXT_ARRAY,
        true,
        enum_range_one,
    )?;
    scalar(
        registry,
        "enum_range",
        &[OID_ANY, OID_ANY],
        OID_TEXT_ARRAY,
        true,
        enum_range_two,
    )?;
    scalar(
        registry,
        "domain_checks",
        &[OID_ANY],
        OID_ANY,
        false,
        domain_checks,
    )?;
    Ok(())
}

/// Resolves the enum type of a value, or reports SQLSTATE 42704.
pub(crate) fn resolve_enum(value: &Datum) -> Result<EnumType, FuncError> {
    let resolver = *ENUM_RESOLVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(definition) = resolver.and_then(|resolve| resolve(value)) {
        return Ok(definition);
    }
    if let Some(data) = crate::introspect::catalog_introspect()
        && let Some(definition) = data.enum_for_datum(value)
    {
        return Ok(definition);
    }
    Err(FuncError::UndefinedType("type \"enum\" does not exist".into()))
}

/// Parses an enum label for the type `oid`, validating it against the
/// definition returned by the installed resolver.
pub(crate) fn enum_from_label(oid: u32, label: &str) -> Result<Datum, FuncError> {
    let candidate = Datum::Enum {
        oid,
        label: label.to_owned(),
    };
    let definition = resolve_enum(&candidate)
        .or_else(|_| resolve_enum(&Datum::Oid(oid)))
        .or_else(|_| resolve_enum(&Datum::Text(label.to_owned())))?;
    definition
        .validate_label(label)
        .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?;
    Ok(Datum::Enum {
        oid: definition.oid,
        label: label.to_owned(),
    })
}

/// Looks up a domain using the installed resolver.
///
/// Returns `None` when no resolver is installed or the resolver does not
/// recognize `value`.
pub(crate) fn lookup_domain(value: &Datum) -> Option<DomainType> {
    let resolver = *DOMAIN_RESOLVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    resolver.and_then(|resolve| resolve(value))
}

/// Resolves the domain type of a value, defaulting to an unconstrained domain
/// over its own type.
pub(crate) fn resolve_domain(value: &Datum) -> DomainType {
    lookup_domain(value).unwrap_or_else(|| DomainType::new(value.type_oid()))
}

/// Extracts the text of a datum for enum label comparison.
fn label_text(value: &Datum) -> Option<String> {
    match value {
        Datum::Text(text) => Some(text.clone()),
        Datum::Null => None,
        other => Some(other.to_string()),
    }
}

/// `enum_first(anyenum)`.
fn enum_first(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let definition = resolve_enum(value)?;
    match definition.labels.first() {
        Some(label) => Ok(Datum::Text(label.clone())),
        None => Err(FuncError::UndefinedType(format!(
            "type with OID {} has no enum labels",
            definition.oid
        ))),
    }
}

/// `enum_last(anyenum)`.
fn enum_last(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let definition = resolve_enum(value)?;
    match definition.labels.last() {
        Some(label) => Ok(Datum::Text(label.clone())),
        None => Err(FuncError::UndefinedType(format!(
            "type with OID {} has no enum labels",
            definition.oid
        ))),
    }
}

/// `enum_range(anyenum)`.
fn enum_range_one(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let definition = resolve_enum(value)?;
    Ok(Datum::Array(
        definition.labels.into_iter().map(Datum::Text).collect(),
    ))
}

/// `enum_range(anyenum, anyenum)`.
fn enum_range_two(args: &[Datum]) -> Result<Datum, FuncError> {
    let lower = args.first().unwrap_or(&Datum::Null);
    let upper = args.get(1).unwrap_or(&Datum::Null);
    let definition = resolve_enum(lower)?;
    let lower_label =
        label_text(lower).ok_or_else(|| FuncError::InvalidArgument("null enum bound".into()))?;
    let upper_label =
        label_text(upper).ok_or_else(|| FuncError::InvalidArgument("null enum bound".into()))?;
    let start = definition
        .sort_order(&lower_label)
        .ok_or_else(|| FuncError::InvalidArgument(format!("invalid enum label {lower_label:?}")))?;
    let end = definition
        .sort_order(&upper_label)
        .ok_or_else(|| FuncError::InvalidArgument(format!("invalid enum label {upper_label:?}")))?;
    let labels = if start <= end {
        definition.labels[start..=end].to_vec()
    } else {
        Vec::new()
    };
    Ok(Datum::Array(labels.into_iter().map(Datum::Text).collect()))
}

/// Validates a value against a domain and returns it unchanged.
///
/// Check constraints are treated as satisfied because the registry has no
/// expression evaluator; NOT NULL and base-type checks are enforced.
///
/// # Errors
///
/// Returns [`FuncError::InvalidArgument`] when the domain rejects the value.
pub fn cast_to_domain(value: &Datum, domain: &DomainType) -> Result<Datum, FuncError> {
    domain
        .validate(value, |_check, _value| Ok(true))
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(value.clone())
}

/// `domain_checks(anyelement)`.
fn domain_checks(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let domain = resolve_domain(value);
    cast_to_domain(value, &domain)
}
