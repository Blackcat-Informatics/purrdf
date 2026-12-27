// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{
    fmt,
    sync::{Arc, OnceLock},
};

use purrdf_core::{FastMap, FastSet, GraphSelector, RdfDataset};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_xsd::XsdDatatype;

use crate::json_schema::{SchemaCompileError, SchemaCompileRequest};
use crate::report::ValidationReport;
use crate::schema_surface::{
    CoverageForm, OntologyExpression, SurfaceProperty, build_form, constraint_is_unconditional,
    visit_class_shape_roots, visit_shape_bodies,
};
use crate::shapes::{Constraint, Path, PropertyShape, Shapes};

use super::{RustModelError, binding_error, validate_resource_graph};

/// Caller-selected storage for a mapped value.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Representation {
    /// Preserve the full native RDF term.
    Native,
    /// Canonical XSD string as an owned Rust string.
    Text,
    /// Canonical XSD Boolean.
    Boolean,
    /// Canonical XSD integer in the signed 128-bit range.
    SignedInteger,
    /// Canonical XSD integer in the unsigned 128-bit range.
    UnsignedInteger,
    /// Canonical single-precision XSD float.
    Float,
    /// Canonical double-precision XSD float.
    Double,
    /// Canonical XSD hex or base64 binary as one byte string.
    Binary,
    /// Native reference to the single declared class in the selected graph.
    Reference,
}

/// A representation decision for one exact caller-owned class and predicate.
#[derive(Debug, Clone, Copy)]
pub struct ModelChoice<'a> {
    /// Exact RDF class IRI.
    pub class: &'a str,
    /// Exact mapped predicate IRI.
    pub predicate: &'a str,
    /// Explicit storage decision.
    pub representation: Representation,
}

/// The Rust paths the generated source names, all supplied by the caller.
///
/// Each is a Rust simple path such as `::my_model::Model`: identifiers, raw
/// identifiers included, separated by `::`, beginning with `::`, `crate`,
/// `self` or `super` or with an identifier. A keyword segment is refused, and
/// so is a `derive` path that ends in `crate`, `self` or `super`. The
/// generator has no default for any of them.
#[derive(Debug, Clone, Copy)]
pub struct ModelPaths<'a> {
    /// The derive macro the generated types use, such as `::my_model::Model`.
    pub derive: &'a str,
    /// The model crate the derive's `crate` attribute and byte strings name.
    pub model: &'a str,
    /// The typed resource module the `resource` attribute and the mappings name.
    pub resource: &'a str,
    /// The module that exports `XsdDatatype` for literal field datatypes.
    pub xsd: &'a str,
}

impl ModelPaths<'_> {
    fn check(&self) -> Result<(), RustModelError> {
        for (role, path) in [
            ("derive", self.derive),
            ("model", self.model),
            ("resource", self.resource),
            ("xsd", self.xsd),
        ] {
            if !rust_path(path) {
                return Err(binding_error(
                    role,
                    "the generated source needs a Rust path from its caller",
                ));
            }
        }
        if !names_item(self.derive) {
            return Err(binding_error(
                "derive",
                "the derive path is written alone and must end in an identifier",
            ));
        }
        Ok(())
    }
}

/// The strict and reserved keywords of the Rust reference (2024 edition),
/// which no path segment may spell except as a raw identifier.
const KEYWORDS: &[&str] = &[
    "Self", "abstract", "as", "async", "await", "become", "box", "break", "const", "continue",
    "crate", "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if",
    "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Whether `text` is an `IDENTIFIER_OR_KEYWORD` of the Rust reference:
/// `XID_Start` or `_`, then `XID_Continue`, and not the lone `_`.
fn identifier_or_keyword(text: &str) -> bool {
    static IDENTIFIER: OnceLock<purrdf_regex::Regex> = OnceLock::new();
    let pattern = IDENTIFIER.get_or_init(|| {
        purrdf_regex::Regex::new(r"(?:\p{XID_Start}|_)\p{XID_Continue}*")
            .expect("static identifier regex is valid")
    });
    text != "_"
        && pattern
            .find(text)
            .is_some_and(|found| found.start() == 0 && found.end() == text.len())
}

/// Whether `segment` is an `IDENTIFIER`: a non-keyword identifier, or a raw
/// identifier `r#name` whose name is not `crate`, `self`, `super` or `Self`.
fn identifier(segment: &str) -> bool {
    match segment.strip_prefix("r#") {
        Some(raw) => {
            identifier_or_keyword(raw) && !matches!(raw, "crate" | "self" | "super" | "Self")
        }
        None => identifier_or_keyword(segment) && !KEYWORDS.contains(&segment),
    }
}

/// Whether `path` is a `SimplePath` of the Rust reference that names an item.
///
/// Segments are identifiers separated by `::`. A path may begin with `::`
/// followed by an identifier, or with `crate`, `self` or `super`; `super` may
/// repeat after a leading `self` or `super`. The emitter writes the `model`,
/// `resource` and `xsd` paths with a name appended after `::` or as the
/// `crate` and `resource` attribute values, where a path of `crate`, `self`
/// or `super` alone is usable. The `derive` path is written alone and must
/// also satisfy [`names_item`].
fn rust_path(path: &str) -> bool {
    let (global, relative) = match path.strip_prefix("::") {
        Some(rest) => (true, rest),
        None => (false, path),
    };
    let mut prefix = !global;
    relative.split("::").enumerate().all(|(index, segment)| {
        let allowed = match segment {
            "crate" | "self" => prefix && index == 0,
            "super" => prefix,
            _ => identifier(segment),
        };
        prefix &= matches!(segment, "self" | "super") && allowed;
        allowed
    })
}

/// Whether a [`rust_path`] ends in an identifier rather than `crate`, `self`
/// or `super`, so that it names an item when written alone.
fn names_item(path: &str) -> bool {
    path.rsplit("::")
        .next()
        .is_some_and(|last| !matches!(last, "crate" | "self" | "super"))
}

/// A generated field symbol and its native property.
#[derive(Debug)]
#[non_exhaustive]
pub struct ModelField {
    /// Exact mapped predicate IRI.
    pub predicate: String,
    /// Generated Rust field identifier.
    pub name: String,
}

/// Generated module and original native SHACL validation authority.
#[derive(Debug)]
pub struct RustModels<'a> {
    source: String,
    names: FastMap<String, String>,
    fields: FastMap<String, Vec<ModelField>>,
    shapes: &'a Shapes,
    prepared: OnceLock<crate::engine::PreparedShapes>,
}

impl<'a> RustModels<'a> {
    /// Generated Rust module source for a consumer of the PurRDF facade.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Generated Rust symbol for an exact class IRI.
    #[must_use]
    pub fn type_name(&self, class: &str) -> Option<&str> {
        self.names.get(class).map(String::as_str)
    }

    /// Mapped fields in predicate IRI order.
    #[must_use]
    pub fn fields(&self, class: &str) -> Option<&[ModelField]> {
        self.fields.get(class).map(Vec::as_slice)
    }

    /// Original parsed shapes, including graph-only constraints.
    #[must_use]
    pub const fn shapes(&self) -> &'a Shapes {
        self.shapes
    }

    /// Validate an exact graph against the original shapes.
    /// # Errors
    /// Propagates graph selection and validation refusals. Ordinary SHACL
    /// violations are returned in the report.
    pub fn validate(
        &self,
        data: &Arc<RdfDataset>,
        graph: &GraphSelector,
    ) -> Result<ValidationReport, RustModelError> {
        let prepared = self
            .prepared
            .get_or_init(|| crate::engine::PreparedShapes::new(Arc::new(self.shapes.clone())));
        validate_resource_graph(data, graph, prepared)
    }
}

struct Declaration<'a> {
    property: &'a PropertyShape,
    unconditional: bool,
}

type Properties<'a> = FastMap<&'a str, FastMap<&'a str, Vec<Declaration<'a>>>>;

fn source_properties(shapes: &Shapes) -> Result<Properties<'_>, RustModelError> {
    let mut properties = Properties::default();
    visit_class_shape_roots(shapes, |class, shape, model, unconditional| {
        properties
            .try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
        let properties = properties.entry(class).or_default();
        visit_shape_bodies(shape, model, unconditional, |body| {
            for entry in body.shape.properties_in(Some(body.model)) {
                let entry =
                    entry.map_err(|error| SchemaCompileError::Materialization(error.into()))?;
                if !entry.deactivated()
                    && let Path::Predicate(predicate) = &entry.property.path
                {
                    properties
                        .try_reserve(1)
                        .map_err(|_| StorageError::AllocationFailed)?;
                    let fields = properties.entry(predicate.as_str()).or_default();
                    fields
                        .try_reserve(1)
                        .map_err(|_| StorageError::AllocationFailed)?;
                    let unconditional = body.unconditional
                        && entry.property.deactivated_when.is_empty()
                        && body.model.property_conditions(entry.property).is_empty()
                        && entry
                            .edge
                            .is_none_or(|edge| edge.deactivated_when.is_empty());
                    fields.push(Declaration {
                        property: entry.property,
                        unconditional,
                    });
                }
            }
            Ok::<(), RustModelError>(())
        })
    })?;
    Ok(properties)
}

fn source_error(
    class: &str,
    predicate: &str,
    definitions: &[Declaration<'_>],
    reason: &'static str,
) -> RustModelError {
    if let Some(property) = definitions
        .iter()
        .map(|entry| entry.property)
        .min_by(|left, right| crate::term::canonical_cmp(&left.id, &right.id))
    {
        (|| {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            Ok(RustModelError::Representation {
                shape: memory.boxed(property.id.try_clone()?)?,
                path: memory.boxed(Path::Predicate(crate::term::NamedNode::try_from_iri(
                    predicate,
                )?))?,
                reason,
            })
        })()
        .unwrap_or_else(RustModelError::Storage)
    } else {
        Memory::new(&mut Resident)
            .string(class)
            .and_then(|class| {
                Memory::new(&mut Resident)
                    .string(predicate)
                    .map(|predicate| (class, predicate))
            })
            .map_or_else(RustModelError::Storage, |(class, predicate)| {
                RustModelError::OntologyRepresentation {
                    class,
                    predicate,
                    reason,
                }
            })
    }
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Native,
    Literal(XsdDatatype, &'static str),
    Reference(&'a str, &'a str),
}

fn value<'a>(
    property: Option<&'a SurfaceProperty>,
    definitions: &'a [Declaration<'a>],
    choice: Option<Representation>,
    names: &'a FastMap<String, String>,
) -> Result<Value<'a>, &'static str> {
    let constraints = storage_constraints(definitions, |_| true);
    let datatype_sets = constraints
        .clone()
        .filter_map(|constraint| match constraint {
            Constraint::Datatype(values) => Some(values.as_slice()),
            _ => None,
        });
    let class_sets = constraints.filter_map(|constraint| match constraint {
        Constraint::Class(values) => Some(values.as_slice()),
        _ => None,
    });
    let first_datatypes = datatype_sets.clone().next();
    let has_datatype =
        first_datatypes.is_some() || property.is_some_and(|field| !field.datatype_iris.is_empty());
    let direct_classes = class_sets.clone().next();
    let ranges = property.map_or(&[][..], |field| field.ranges.as_slice());
    let has_range = direct_classes.is_some() || !ranges.is_empty();
    match choice {
        Some(Representation::Native) => return Ok(Value::Native),
        Some(Representation::Reference) => {
            let class = match (direct_classes, ranges) {
                (Some([class]), _)
                    if class_sets
                        .clone()
                        .all(|classes| classes == std::slice::from_ref(class)) =>
                {
                    Some(class.as_str())
                }
                (None, [OntologyExpression::Named(class)]) => Some(class.as_str()),
                _ => None,
            };
            if !has_datatype
                && let Some(class) = class
                && let Some(ty) = names.get(class)
            {
                return Ok(Value::Reference(class, ty));
            }
            return Err("a Rust reference needs one declared class with a generated type");
        }
        None if !has_datatype && !has_range => return Ok(Value::Native),
        None => return Err("choose native or explicit typed Rust storage"),
        _ => {}
    }
    let datatype = if let Some(first) = first_datatypes {
        let mut admitted = first.iter().filter(|node| {
            datatype_sets
                .clone()
                .all(|alternatives| alternatives.contains(node))
        });
        admitted
            .next()
            .filter(|_| admitted.next().is_none())
            .map(crate::term::NamedNode::as_str)
    } else {
        property
            .filter(|field| field.datatype_iris.len() == 1)
            .and_then(|field| field.datatype_iris.first())
            .map(String::as_str)
    };
    let datatype = datatype
        .and_then(XsdDatatype::from_iri)
        .ok_or("a Rust scalar needs one supported XSD datatype")?;
    let rust: &'static str = match choice {
        Some(Representation::Text) if datatype == XsdDatatype::String => "String",
        Some(Representation::Boolean) if datatype == XsdDatatype::Boolean => "bool",
        Some(Representation::SignedInteger) if datatype.is_integer_family() => "i128",
        Some(Representation::UnsignedInteger)
            if datatype.integer_range().is_some_and(|(_, max)| max >= 0) =>
        {
            "u128"
        }
        Some(Representation::Float) if datatype == XsdDatatype::Float => "f32",
        Some(Representation::Binary)
            if matches!(datatype, XsdDatatype::HexBinary | XsdDatatype::Base64Binary) =>
        {
            "Bytes"
        }
        Some(Representation::Double) if datatype == XsdDatatype::Double => "f64",
        _ => return Err("the Rust scalar does not match the declared datatype"),
    };
    Ok(Value::Literal(datatype, rust))
}

fn storage_constraints<'a>(
    definitions: &'a [Declaration<'a>],
    include: impl Fn(&PropertyShape) -> bool + Clone + 'a,
) -> impl Iterator<Item = &'a Constraint> + Clone {
    definitions
        .iter()
        .filter(move |entry| entry.unconditional && include(entry.property))
        .flat_map(|entry| {
            let property = entry.property;
            property
                .constraints
                .iter()
                .enumerate()
                .filter_map(move |(index, constraint)| {
                    constraint_is_unconditional(&property.constraint_annotations, index)
                        .then_some(constraint)
                })
        })
}

fn occurrence(definitions: &[Declaration<'_>]) -> (u64, u64) {
    let (mut lower, mut upper) = (0, u64::MAX);
    // Count constraints on dynamically produced value nodes do not bound the
    // number of ordinary assertions read by a native resource field.
    for constraint in storage_constraints(definitions, |property| {
        property.values.is_none() && property.default_value.is_none()
    }) {
        match constraint {
            Constraint::MinCount(count) => lower = lower.max(*count),
            Constraint::MaxCount(count) => upper = upper.min(*count),
            _ => {}
        }
    }
    (lower, upper)
}

fn symbol(prefix: &str, iri: &str, used: &mut FastSet<String>) -> Result<String, StorageError> {
    let local = iri.rsplit(['#', '/', ':']).next().unwrap_or(iri);
    let is_field = prefix == "field_";
    let mut base = String::new();
    base.try_reserve(
        prefix
            .len()
            .checked_add(local.len())
            .ok_or(StorageError::SizeOverflow)?,
    )
    .map_err(|_| StorageError::AllocationFailed)?;
    base.push_str(prefix);
    for ch in local.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(if is_field {
                ch.to_ascii_lowercase()
            } else {
                ch
            });
        } else if is_field {
            base.push('_');
        }
    }
    let mut name = Memory::new(&mut Resident).string(&base)?;
    let mut suffix = 2_usize;
    while used.contains(&name) {
        let separator = if is_field { "_" } else { "" };
        name = rendered(format_args!("{base}{separator}{suffix}"))?;
        suffix = suffix.checked_add(1).ok_or(StorageError::SizeOverflow)?;
    }
    used.insert(Memory::new(&mut Resident).string(&name)?);
    Ok(name)
}

struct Field<'a> {
    name: String,
    predicate: &'a str,
    cardinality: &'static str,
    wrapper: &'static str,
    value: Value<'a>,
}

/// Generate typed Rust from the native ontology relation and original SHACL.
///
/// Direct writable predicates become resource fields. Additional graph
/// constraints retain their native validation semantics. Non-direct paths
/// remain on the original shapes and do not become writable fields. Neither
/// do prohibited predicates or the resource-owned `rdf:type` assertion.
/// Conditionally active constraints stay in native validation and do not
/// determine a field's storage contract.
///
/// A native resource read requires an asserted `rdf:type` for the mapped
/// class in the exact selected graph and reads its ordinary assertions.
/// Original SHACL validation retains its target and class semantics,
/// including subclass reasoning. Neither check implies the other.
///
/// The generated source names only the Rust paths in `paths`.
///
/// # Errors
/// Refuses an empty or malformed path in `paths` as a binding error naming
/// its role. Propagates schema and storage refusals. Identifies missing or
/// incompatible storage decisions at the source shape and path, or at the
/// ontology field.
pub fn compile_rust_models<'a>(
    request: &'a SchemaCompileRequest<'_>,
    choices: &[ModelChoice<'_>],
    paths: &ModelPaths<'_>,
) -> Result<RustModels<'a>, RustModelError> {
    paths.check()?;
    let surface = build_form(request, CoverageForm::Relation)?;
    let sources = source_properties(request.shapes())?;
    let mut options = FastMap::default();
    options
        .try_reserve(choices.len())
        .map_err(|_| StorageError::AllocationFailed)?;
    for option in choices {
        if options
            .insert((option.class, option.predicate), option.representation)
            .is_some()
        {
            return Err(binding_error(
                option.predicate,
                "duplicate representation decision",
            ));
        }
    }
    let width = surface.classes.len();
    let mut types = FastSet::default();
    types
        .try_reserve(width)
        .map_err(|_| StorageError::AllocationFailed)?;
    let mut names = FastMap::default();
    names
        .try_reserve(width)
        .map_err(|_| StorageError::AllocationFailed)?;
    for class in surface.classes.keys() {
        names.insert(
            Memory::new(&mut Resident).string(class)?,
            symbol("Model", class, &mut types)?,
        );
    }
    let mut source = String::new();
    let mut fields = FastMap::default();
    fields
        .try_reserve(width)
        .map_err(|_| StorageError::AllocationFailed)?;
    for (class, definition) in &surface.classes {
        // HasShape cells belong to the original native declarations. The
        // ontology relation only materializes supplemental unshaped fields.
        let direct = sources.get(class.as_str());
        let width = definition
            .properties
            .len()
            .checked_add(direct.map_or(0, FastMap::len))
            .ok_or(StorageError::SizeOverflow)?;
        let mut predicates = Vec::new();
        predicates
            .try_reserve(width)
            .map_err(|_| StorageError::AllocationFailed)?;
        predicates.extend(definition.properties.keys().map(String::as_str));
        if let Some(direct) = direct {
            predicates.extend(direct.keys().copied());
        }
        predicates.sort_unstable();
        predicates.dedup();
        let width = predicates.len();
        let mut names_used = FastSet::default();
        names_used
            .try_reserve(width)
            .map_err(|_| StorageError::AllocationFailed)?;
        let mut layout = Vec::new();
        layout
            .try_reserve(width)
            .map_err(|_| StorageError::AllocationFailed)?;
        let mut model_fields = Vec::new();
        model_fields
            .try_reserve(width)
            .map_err(|_| StorageError::AllocationFailed)?;
        for predicate in predicates {
            let declarations = direct
                .and_then(|fields| fields.get(predicate))
                .map_or(&[][..], Vec::as_slice);
            let property = declarations
                .is_empty()
                .then(|| definition.properties.get(predicate))
                .flatten();
            let error = |reason| source_error(class, predicate, declarations, reason);
            let preference = options.remove(&(class.as_str(), predicate));
            let (lower, upper) = occurrence(declarations);
            if lower > upper {
                return Err(error("inconsistent SHACL cardinality"));
            }
            if predicate == purrdf_iri::vocab::rdf::TYPE || upper == 0 {
                if preference.is_some() {
                    let reason = if upper == 0 {
                        "a property prohibited by its count has no mapped field"
                    } else {
                        "the resource class assertion owns the RDF type predicate"
                    };
                    return Err(error(reason));
                }
                continue;
            }
            let value = value(property, declarations, preference, &names).map_err(error)?;
            let (cardinality, wrapper) = match (lower, upper) {
                (1, 1) => ("Scalar", ""),
                (0, 1) => ("Optional", "Option"),
                _ => ("Set", "Vec"),
            };
            let name = symbol("field_", predicate, &mut names_used)?;
            model_fields.push(ModelField {
                predicate: Memory::new(&mut Resident).string(predicate)?,
                name: Memory::new(&mut Resident).string(&name)?,
            });
            layout.push(Field {
                name,
                predicate,
                cardinality,
                wrapper,
                value,
            });
        }
        emit_type(&mut source, paths, class, &names[class], &layout)?;
        fields.insert(Memory::new(&mut Resident).string(class)?, model_fields);
    }
    if let Some((_, predicate)) = options.keys().min() {
        return Err(binding_error(
            predicate,
            "no mapped field uses this decision",
        ));
    }
    Ok(RustModels {
        source,
        names,
        fields,
        shapes: request.shapes(),
        prepared: OnceLock::new(),
    })
}

fn rendered(arguments: fmt::Arguments<'_>) -> Result<String, StorageError> {
    Memory::new(&mut Resident).format(&arguments)
}

fn push(out: &mut String, arguments: fmt::Arguments<'_>) -> Result<(), StorageError> {
    let mut resident = Resident;
    let mut memory = Memory::resume(&mut resident, out.capacity());
    let mut result = Ok(());
    memory.append_text(out, |sink| result = sink.write_fmt(arguments))?;
    result.map_err(|_| StorageError::FormattingFailed)
}

fn emit_type(
    out: &mut String,
    paths: &ModelPaths<'_>,
    class: &str,
    name: &str,
    fields: &[Field<'_>],
) -> Result<(), StorageError> {
    let ModelPaths {
        derive,
        model,
        resource,
        xsd,
    } = *paths;
    push(
        out,
        format_args!(
            "/// RDF resource mapped to {class:?}.\n#[derive({derive})]\n#[model(crate = {model}, resource = {resource})]\npub struct {name} {{\n"
        ),
    )?;
    for field in fields {
        let Field {
            name,
            predicate,
            wrapper,
            value,
            ..
        } = field;
        let (kind, argument, close) = match value {
            Value::Native => ("NativeTerm", "", ""),
            Value::Literal(_, "Bytes") => {
                push(
                    out,
                    format_args!(
                        "    /// Native predicate {predicate:?}.\n    pub {name}: {wrapper}{open}{resource}::ModelLiteral<{model}::Bytes>{end},\n",
                        open = if wrapper.is_empty() { "" } else { "<" },
                        end = if wrapper.is_empty() { "" } else { ">" },
                    ),
                )?;
                continue;
            }
            Value::Literal(_, rust) => ("ModelLiteral<", *rust, ">"),
            Value::Reference(_, rust) => ("ResourceRef<", *rust, ">"),
        };
        let (open, end) = if wrapper.is_empty() {
            ("", "")
        } else {
            ("<", ">")
        };
        push(
            out,
            format_args!(
                "    /// Native predicate {predicate:?}.\n    pub {name}: {wrapper}{open}{resource}::{kind}{argument}{close}{end},\n"
            ),
        )?;
    }
    push(
        out,
        format_args!(
            "}}\nimpl {name} {{\n    /// Native resource mapping.\n    /// # Errors\n    /// Propagates mapping validation.\n    pub fn mapping() -> Result<{resource}::Mapping<'static>, {resource}::Fault> {{\n        const FIELDS: &[{resource}::Field<'static>] = &[\n"
        ),
    )?;
    for field in fields {
        let Field {
            name,
            predicate,
            cardinality,
            value,
            ..
        } = field;
        match value {
            Value::Literal(datatype, rust) => {
                let (prefix, separator) = if *rust == "Bytes" {
                    (model, "::")
                } else {
                    ("", "")
                };
                push(
                    out,
                    format_args!(
                        "            {resource}::Field::literal::<{prefix}{separator}{rust}>({name:?}, {predicate:?}, {resource}::Cardinality::{cardinality}, {xsd}::XsdDatatype::{datatype:?}),\n"
                    ),
                )?;
            }
            Value::Native => push(
                out,
                format_args!(
                    "            {resource}::Field {{ name: {name:?}, predicate: {predicate:?}, cardinality: {resource}::Cardinality::{cardinality}, value: {resource}::ValueKind::Native }},\n"
                ),
            )?,
            Value::Reference(class, _) => push(
                out,
                format_args!(
                    "            {resource}::Field {{ name: {name:?}, predicate: {predicate:?}, cardinality: {resource}::Cardinality::{cardinality}, value: {resource}::ValueKind::Reference {{ class: {class:?} }} }},\n"
                ),
            )?,
        }
    }
    push(
        out,
        format_args!(
            "        ];\n        {resource}::Mapping::new({class:?}, FIELDS)\n    }}\n}}\n"
        ),
    )
}
