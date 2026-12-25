// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native typed resource mappings and graph-level SHACL validation.

use std::fmt;
use std::sync::Arc;

use purrdf_core::{
    FastMap, FastSet, GraphSelector, RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfLiteral,
    TermId, ViewLimits,
};
use purrdf_iri::vocab::{rdf, sh};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_rdf::resource::{Cardinality, Fault, Mapping, ValueKind};
use purrdf_xsd::XsdDatatype;

use crate::error::ShapesError;
use crate::report::ValidationReport;
use crate::shapes::{Constraint, NodeKindValue, Path, Shapes};
use crate::term::Term;

mod compile;

pub use compile::{ModelChoice, ModelField, Representation, RustModels, compile_rust_models};

/// A failure to represent a schema or realize its native graph contract.
#[derive(Debug)]
#[non_exhaustive]
pub enum RustModelError {
    /// The ontology relation could not be compiled.
    Schema(Box<crate::json_schema::SchemaCompileError>),
    /// A source property cannot use the current representation.
    Representation {
        /// The original SHACL property shape.
        shape: Box<Term>,
        /// The original property path.
        path: Box<Path>,
        /// The unmet representation requirement.
        reason: &'static str,
    },
    /// An ontology-derived field has no direct SHACL property declaration.
    OntologyRepresentation {
        /// Exact class IRI in the native ontology relation.
        class: String,
        /// Exact property IRI in that relation.
        predicate: String,
        /// The unmet representation requirement.
        reason: &'static str,
    },
    /// The explicit reverse shape bindings or field representation are invalid.
    Binding {
        /// The offending identifier: a binding's field name or shape IRI, the
        /// node shape IRI, a representation choice's predicate, or the class or
        /// comparison predicate IRI of an authored constraint.
        name: String,
        /// The unmet binding requirement.
        reason: &'static str,
    },
    /// The requested data graph is not an exact supported RDF graph.
    GraphSelector(Box<Fault>),
    /// The selected native data or emitted shape graph could not be built.
    Graph(Box<RdfDiagnostic>),
    /// Native storage admission refused.
    Storage(StorageError),
    /// The native SHACL validator refused the request. SHACL violations are
    /// returned in a successful validation report instead.
    Validation(Box<ShapesError>),
}

impl thin_rust_error::StructuredError for RustModelError {
    thin_rust_error::error_visit! {
        Schema(cause) => "shacl-rust-model-schema" { "cause" => Cause(cause.as_ref()) },
        Representation { shape, path, reason } => "shacl-rust-model-representation" {
            "shape" => Record(shape.as_ref()), "path" => Record(path.as_ref()), "reason" => Text(reason)
        },
        OntologyRepresentation { class, predicate, reason } => "shacl-rust-model-ontology-representation" {
            "class" => Identifier(class), "predicate" => Identifier(predicate), "reason" => Text(reason)
        },
        Binding { name, reason } => "shacl-rust-model-binding" {
            "name" => Text(name), "reason" => Text(reason)
        },
        GraphSelector(cause) => "shacl-rust-model-graph-selector" { "cause" => Cause(cause.as_ref()) },
        Graph(cause) => "shacl-rust-model-graph" { "cause" => Cause(cause.as_ref()) },
        Storage(cause) => "shacl-rust-model-storage" { "cause" => Cause(cause) },
        Validation(cause) => "shacl-rust-model-validation" { "cause" => Cause(cause.as_ref()) },
    }
}

impl fmt::Display for RustModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schema(error) => error.fmt(f),
            Self::Representation {
                shape,
                path,
                reason,
            } => {
                write!(f, "SHACL shape {shape:?}, path {path:?}: {reason}")
            }
            Self::OntologyRepresentation {
                class,
                predicate,
                reason,
            } => {
                write!(
                    f,
                    "ontology class {class:?}, predicate {predicate:?}: {reason}"
                )
            }
            Self::Binding { name, reason } => {
                write!(f, "resource shape binding {name:?}: {reason}")
            }
            Self::GraphSelector(error) => error.fmt(f),
            Self::Graph(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::Validation(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RustModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Schema(error) => Some(error.as_ref()),
            Self::GraphSelector(error) => Some(error.as_ref()),
            Self::Graph(error) => Some(error.as_ref()),
            Self::Storage(error) => Some(error),
            Self::Validation(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

thin_rust_error::variant_from!(RustModelError { Storage(StorageError) });

impl RustModelError {
    fn boxed<T>(error: T, wrap: impl FnOnce(Box<T>) -> Self) -> Self {
        Memory::new(&mut Resident)
            .boxed(error)
            .map_or_else(Self::Storage, wrap)
    }
}

impl From<crate::json_schema::SchemaCompileError> for RustModelError {
    fn from(error: crate::json_schema::SchemaCompileError) -> Self {
        Self::boxed(error, Self::Schema)
    }
}

/// Validate only the explicitly selected graph using the prepared shapes. Named graph membership and the statement layer are selected before
/// invoking SHACL. This does not validate across the union of data graphs.
///
/// # Errors
/// Refuses wildcard graph selection, broken native graph construction, or a
/// native validation failure. A graph that violates a shape returns its
/// complete report rather than a mapping error.
pub fn validate_resource_graph(
    data: &Arc<RdfDataset>,
    graph: &GraphSelector,
    prepared: &crate::engine::PreparedShapes,
) -> Result<ValidationReport, RustModelError> {
    prepared
        .bind_resource_graph(data, graph)?
        .validate()
        .map_err(crate::report::CompleteValidationError::into_shapes)
        .map_err(validation_error)
}

impl crate::engine::PreparedShapes {
    /// Bind only the requested graph. An absent graph is empty. A declared
    /// shapes graph remains visible to SHACL-SPARQL under its own name.
    ///
    /// # Errors
    /// Refuses invalid selectors, failed admission or target acquisition.
    pub fn bind_resource_graph(
        &self,
        data: &Arc<RdfDataset>,
        graph: &GraphSelector,
    ) -> Result<crate::engine::PreparedValidator, RustModelError> {
        self.bind_resource_graph_with_limits(data, graph, ViewLimits::default())
    }

    /// Bind an exact graph with explicit retention limits for the SPARQL
    /// composite when the shapes graph has a name. Core reads the original
    /// selection. If retaining the full source exceeds the composite budget,
    /// only the selected records are copied and charged alongside the shapes.
    ///
    /// # Errors
    /// Refuses invalid selectors, failure to admit the selected graph and
    /// shapes together, storage failure or target acquisition failure.
    pub fn bind_resource_graph_with_limits(
        &self,
        data: &Arc<RdfDataset>,
        graph: &GraphSelector,
        limits: ViewLimits,
    ) -> Result<crate::engine::PreparedValidator, RustModelError> {
        self.bind(resource_data(data, graph, self.shapes(), limits)?)
            .map_err(validation_error)
    }
}

fn validation_error(error: ShapesError) -> RustModelError {
    RustModelError::boxed(error, RustModelError::Validation)
}

fn resource_data(
    data: &Arc<RdfDataset>,
    graph: &GraphSelector,
    shapes: &Shapes,
    limits: ViewLimits,
) -> Result<crate::data::ShaclData, RustModelError> {
    use crate::data_view::ShaclDatasetView;
    use purrdf_rdf::ir::{CompositeSource, GraphPlacement};

    purrdf_rdf::resource::validate_graph(graph)
        .map_err(|error| RustModelError::boxed(error, RustModelError::GraphSelector))?;
    let (view, name) = match graph {
        GraphSelector::Default => (ShaclDatasetView::default_graph(Arc::clone(data)), None),
        GraphSelector::Named(name) => {
            let view = match data.as_ref().term_id_by_value(name) {
                Some(id) => ShaclDatasetView::named_graph(Arc::clone(data), id),
                None => ShaclDatasetView::absent_graph(Arc::clone(data), name)?,
            };
            (view, Some(name))
        }
        GraphSelector::Any => unreachable!("validated exact selector"),
    };
    let core = Arc::new(view);
    if shapes.shapes_graph.is_none() {
        return Ok(crate::data::ShaclData::from_views(
            Arc::clone(&core),
            core,
            None,
        ));
    }
    let selected = name
        .map(purrdf_core::TermValue::try_clone)
        .transpose()
        .map_err(|_| StorageError::AllocationFailed)?;
    let compose =
        |source| crate::engine::build_sparql_view(source, Arc::clone(&core), shapes, None, limits);
    let shared = CompositeSource::new(Arc::clone(data))
        .with_graph_placement(GraphPlacement::Selected(selected));
    let (sparql, iri) = match compose(shared) {
        Ok(view) => view,
        Err(ShapesError::ViewAdmission(error)) if error.is_retention_limit() => {
            let compact = CompositeSource::from_compact_graph(data, name, limits)
                .map_err(|error| RustModelError::boxed(error, RustModelError::Graph))?;
            let view = compose(compact).map_err(validation_error)?;
            view.0.record_materialization();
            view
        }
        Err(error) => return Err(validation_error(error)),
    };
    Ok(crate::data::ShaclData::from_views(core, sparql, iri))
}

/// Caller-supplied identity for a mapped property's SHACL declaration.
#[derive(Clone, Copy, Debug)]
pub struct ResourceShapeBinding<'a> {
    /// The stable field name in the Rust mapping.
    pub field: &'static str,
    /// The caller's absolute property shape IRI.
    pub shape: &'a str,
    /// Explicit native graph constraints beyond the Rust field's storage.
    pub constraints: &'a [Constraint],
}

/// Emit the structural SHACL declarations of a validated resource mapping.
///
/// The caller supplies every shape identity. Fields retain the mapping's
/// predicate, cardinality, literal datatype or reference class. The returned
/// RDF dataset is a standalone shapes graph. Bindings can additionally declare
/// singleton classes and node kinds, and equality, disjointness or ordering
/// comparisons over direct predicates. The result uses SHACL's semantics, not the Rust
/// literal converter's canonical lexical forms or numeric storage limits.
///
/// # Errors
/// Refuses incomplete, duplicate or invalid shape bindings and field
/// representations that it cannot express as direct property constraints.
/// Propagates native graph creation and storage failures.
pub fn emit_resource_shapes(
    mapping: &Mapping<'_>,
    node_shape: &str,
    bindings: &[ResourceShapeBinding<'_>],
) -> Result<Arc<RdfDataset>, RustModelError> {
    let mut shapes = FastMap::default();
    let mut identities = FastSet::default();
    shapes
        .try_reserve(bindings.len())
        .map_err(|_| StorageError::AllocationFailed)?;
    identities
        .try_reserve(
            bindings
                .len()
                .checked_add(1)
                .ok_or(StorageError::SizeOverflow)?,
        )
        .map_err(|_| StorageError::AllocationFailed)?;
    check_iri(node_shape, SHAPE_IDENTITY)?;
    identities.insert(node_shape);
    for binding in bindings {
        check_iri(binding.shape, SHAPE_IDENTITY)?;
        if !identities.insert(binding.shape) || shapes.insert(binding.field, binding).is_some() {
            return Err(binding_error(
                binding.field,
                "duplicate field or shape identity",
            ));
        }
    }
    if shapes.len() != mapping.fields().len() {
        return Err(binding_error(
            node_shape,
            "one shape identity per mapped field is required",
        ));
    }
    let mut graph = RdfDatasetBuilder::new();
    let root = graph.intern_iri(node_shape)?;
    iri_triple(&mut graph, root, rdf::TYPE, sh::NODE_SHAPE)?;
    iri_triple(&mut graph, root, sh::TARGET_CLASS, mapping.class())?;
    for field in mapping.fields() {
        let binding = shapes
            .get(field.name)
            .ok_or_else(|| binding_error(field.name, "the mapped field has no shape identity"))?;
        let property = graph.intern_iri(binding.shape)?;
        let property_predicate = graph.intern_iri(sh::PROPERTY)?;
        graph.push_quad(root, property_predicate, property, None)?;
        iri_triple(&mut graph, property, rdf::TYPE, sh::PROPERTY_SHAPE)?;
        iri_triple(&mut graph, property, sh::PATH, field.predicate)?;
        emit_counts(&mut graph, property, binding, field.cardinality)?;
        match field.value {
            ValueKind::Native => {}
            ValueKind::Literal { datatype, .. } => {
                iri_triple(&mut graph, property, sh::DATATYPE, datatype.iri())?;
            }
            ValueKind::Reference { class } => {
                iri_triple(&mut graph, property, sh::CLASS, class)?;
            }
            _ => {
                return Err(binding_error(
                    field.name,
                    "unsupported RDF value representation",
                ));
            }
        }
        emit_graph_constraints(&mut graph, property, binding, field.value)?;
    }
    graph
        .freeze()
        .map_err(|error| RustModelError::boxed(error, RustModelError::Graph))
}

fn emit_counts(
    graph: &mut RdfDatasetBuilder,
    property: TermId,
    binding: &ResourceShapeBinding<'_>,
    cardinality: Cardinality,
) -> Result<(), RustModelError> {
    let error = |reason| binding_error(binding.shape, reason);
    let (base_min, base_max) = match cardinality {
        Cardinality::Scalar => (Some(1), Some(1)),
        Cardinality::Optional => (None, Some(1)),
        Cardinality::Set => (None, None),
        Cardinality::List => {
            return Err(error(
                "RDF list validity is not a direct property constraint",
            ));
        }
    };
    let (mut min, mut max) = (None, None);
    for constraint in binding.constraints {
        let (slot, bound) = match constraint {
            Constraint::MinCount(bound) => (&mut min, *bound),
            Constraint::MaxCount(bound) => (&mut max, *bound),
            _ => continue,
        };
        if slot.replace(bound).is_some() {
            return Err(error("duplicate authored count bound"));
        }
    }
    if base_min
        .zip(min)
        .is_some_and(|(base, chosen)| chosen < base)
        || base_max
            .zip(max)
            .is_some_and(|(base, chosen)| chosen > base)
    {
        return Err(error("authored count is wider than storage"));
    }
    let (min, max) = (min.or(base_min), max.or(base_max));
    if min.zip(max).is_some_and(|(min, max)| min > max) {
        return Err(error("inconsistent authored count"));
    }
    for (predicate, bound) in [(sh::MIN_COUNT, min), (sh::MAX_COUNT, max)] {
        if let Some(bound) = bound {
            let predicate = graph.intern_iri(predicate)?;
            let object = graph.intern_literal(RdfLiteral::typed(
                Memory::new(&mut Resident).format(&format_args!("{bound}"))?,
                XsdDatatype::Integer.iri(),
            ))?;
            graph.push_quad(property, predicate, object, None)?;
        }
    }
    Ok(())
}

fn emit_graph_constraints(
    graph: &mut RdfDatasetBuilder,
    property: TermId,
    binding: &ResourceShapeBinding<'_>,
    value: ValueKind<'_>,
) -> Result<(), RustModelError> {
    let error = |reason| binding_error(binding.shape, reason);
    let mut kind = None;
    for constraint in binding.constraints {
        match constraint {
            Constraint::MinCount(_) | Constraint::MaxCount(_) => {}
            Constraint::Class(classes) => {
                let [class] = classes.as_slice() else {
                    return Err(error("expected one class per authored class constraint"));
                };
                check_iri(class.as_str(), "authored class must be an absolute IRI")?;
                iri_triple(graph, property, sh::CLASS, class.as_str())?;
            }
            Constraint::NodeKind(kinds) => {
                let [declaration] = kinds.as_slice() else {
                    return Err(error("expected one authored node kind"));
                };
                if kind.replace(declaration).is_some() {
                    return Err(error("more than one authored node kind"));
                }
            }
            other => {
                let (predicate, path) = match other {
                    Constraint::Equals(path) => (sh::EQUALS, path),
                    Constraint::Disjoint(path) => (sh::DISJOINT, path),
                    Constraint::LessThan(path) => (sh::LESS_THAN, path),
                    Constraint::LessThanOrEquals(path) => (sh::LESS_THAN_OR_EQUALS, path),
                    _ => return Err(error("unsupported authored graph constraint")),
                };
                let Path::Predicate(other) = path else {
                    return Err(error("expected a direct comparison predicate"));
                };
                check_iri(
                    other.as_str(),
                    "comparison predicate must be an absolute IRI",
                )?;
                iri_triple(graph, property, predicate, other.as_str())?;
            }
        }
    }
    let kind = match (value, kind) {
        (ValueKind::Reference { .. }, None) => Some(&NodeKindValue::BlankNodeOrIri),
        (ValueKind::Reference { .. }, Some(kind))
            if !matches!(
                kind,
                NodeKindValue::BlankNode | NodeKindValue::Iri | NodeKindValue::BlankNodeOrIri
            ) =>
        {
            return Err(error(
                "node kind must stay within native resource references",
            ));
        }
        (_, kind) => kind,
    };
    if let Some(kind) = kind {
        iri_triple(graph, property, sh::NODE_KIND, kind.iri())?;
    }
    Ok(())
}

fn binding_error(name: &str, reason: &'static str) -> RustModelError {
    Memory::new(&mut Resident)
        .string(name)
        .map_or_else(RustModelError::Storage, |name| RustModelError::Binding {
            name,
            reason,
        })
}

const SHAPE_IDENTITY: &str = "shape identity must be an absolute IRI";

fn check_iri(name: &str, reason: &'static str) -> Result<(), RustModelError> {
    if matches!(purrdf_iri::is_absolute(name), Ok(true)) {
        Ok(())
    } else {
        Err(binding_error(name, reason))
    }
}

fn iri_triple(
    graph: &mut RdfDatasetBuilder,
    subject: TermId,
    predicate: &str,
    object: &str,
) -> Result<(), StorageError> {
    let predicate = graph.intern_iri(predicate)?;
    let object = graph.intern_iri(object)?;
    graph.push_quad(subject, predicate, object, None)
}
