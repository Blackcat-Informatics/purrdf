// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Rust resource models generated from SHACL, and SHACL validation of one
//! exact graph.

use std::fmt;
use std::sync::Arc;

use purrdf_core::{GraphSelector, RdfDataset, RdfDiagnostic, TermValue, ViewLimits};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

use crate::error::ShapesError;
use crate::report::ValidationReport;
use crate::shapes::{Path, Shapes};
use crate::term::Term;

mod compile;

pub use compile::{
    ModelChoice, ModelField, ModelPaths, Representation, RustModels, compile_rust_models,
};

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
    GraphSelector {
        /// The unmet graph requirement.
        reason: &'static str,
    },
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
        GraphSelector { reason } => "shacl-rust-model-graph-selector" { "reason" => Text(reason) },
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
            Self::GraphSelector { reason } => write!(f, "data graph: {reason}"),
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

    exact_graph(graph).map_err(|reason| RustModelError::GraphSelector { reason })?;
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
        .map(TermValue::try_clone)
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

/// Admit the default graph or one named graph whose name is an absolute IRI
/// or a scoped blank node.
fn exact_graph(graph: &GraphSelector) -> Result<(), &'static str> {
    match graph {
        GraphSelector::Default | GraphSelector::Named(TermValue::Blank { .. }) => Ok(()),
        GraphSelector::Named(TermValue::Iri(iri)) => {
            if matches!(purrdf_iri::is_absolute(iri), Ok(true)) {
                Ok(())
            } else {
                Err("vocabulary and resource IRIs must be absolute")
            }
        }
        GraphSelector::Named(_) => Err("resource identity must be an IRI or scoped blank"),
        GraphSelector::Any => Err("resource graph must be exact"),
    }
}

fn binding_error(name: &str, reason: &'static str) -> RustModelError {
    Memory::new(&mut Resident)
        .string(name)
        .map_or_else(RustModelError::Storage, |name| RustModelError::Binding {
            name,
            reason,
        })
}
