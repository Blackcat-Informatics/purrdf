// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The error every shapes-graph entry point returns.
//!
//! Most of what can go wrong while turning a shapes document into a verdict is a message for
//! a human — a syntax error, an unsupported construct, a SPARQL body that does not parse —
//! and is carried as one ([`ShapesError::Invalid`]). An incomplete `owl:imports` closure is
//! different: a caller can act on it programmatically, by supplying the
//! documents it names, and it must read the same on every host. So it is its own variant,
//! carrying the typed [`ShapesImportError`], and a caller branches on the variant rather
//! than on message text. A shapes graph that uses the SHACL JavaScript Extensions is the
//! other: SHACL-JS is a 2017 Working Group Note, not SHACL 1.2, and this engine has no
//! JavaScript engine, so a shape that reaches SHACL-JS is refused typed
//! ([`ShapesError::ShaclJs`]), naming the extension, the node and the term, rather than
//! reading like a malformed graph. SHACL-JS that no shape reaches is declared vocabulary
//! and loads.
//!
//! Materialization can refuse a logical capacity or physical allocation. Its original
//! [`ShapesError::Storage`] cause survives query, expression and rule execution; it is
//! not a malformed-shape verdict.
//!
//! Two refusals of SHACL-SPARQL and SHACL-AF declarations are typed as well, because they
//! answer to two different sentences of the specifications and a caller must be able to
//! tell them apart:
//!
//! * [`ShapesError::IllFormed`] — a declaration violates a SYNTAX RULE. SHACL 1.2 Core,
//!   "Handling of Ill-formed Shapes Graphs": "If the shapes graph contains ill-formed
//!   nodes, then the result of the validation process is undefined. A SHACL processor
//!   SHOULD produce a failure in this case." The sentence has no reachability qualifier,
//!   so the load fails whether or not any shape reaches the declaration, and the
//!   refusal lists EVERY such violation in the graph, each naming its declaration and
//!   syntax rule ([`IllFormedShapesGraph`]).
//! * [`ShapesError::Prebinding`] — a query that is EXECUTED with pre-bound variables
//!   violates a pre-binding restriction. SHACL 1.2 SPARQL Extensions, Appendix A:
//!   "SHACL-SPARQL processors MUST report a failure when it is operating on a shapes
//!   graph that contains SHACL-SPARQL queries (via sh:ask, sh:construct and sh:select)
//!   that are executed with pre-bound variables and violate any of these MUST
//!   restrictions." The failure is scoped to queries that execute, so it is raised where
//!   the engine determines that a query executes ([`PrebindingViolation`]); the same
//!   query nowhere executed is reported by `lint` instead (its `unexecuted` section).

use std::fmt;

use crate::imports::ShapesImportError;

/// Why a shapes-graph entry point refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShapesError {
    /// An RDF or IRI validation failure with the original diagnostic and cause.
    Rdf(Box<purrdf_core::RdfDiagnostic>),
    /// Original shape-file discovery or read failure, including its native path and cause.
    ShapeFiles(Box<crate::shape_union::ShapeFilesError>),
    /// Original native aggregate, environment or function-binding failure.
    SparqlOperation(Box<crate::sparql::OperationError>),
    /// The query and declaration refused by the native SPARQL parser.
    SparqlSyntax(Box<crate::sparql::SyntaxError>),
    /// Original declaration, result annotation and rejected RDF terms.
    ResultAnnotation(Box<crate::result_annotations::AnnotationError>),
    /// Original SPARQL-RL document refusal and native condition.
    Srl(Box<crate::srl::SrlError>),
    /// Original failure while executing the selected rules entailment regime.
    RulesEntailment(Box<Self>),
    /// Original rule well-formedness condition and operands.
    RuleWellFormedness(crate::srl::ir::WellFormednessError),
    /// An instantiated head or data triple that cannot enter an RDF graph.
    RuleTriple(Box<crate::srl::InvalidTriple>),
    /// Original rule source, check level, rule set or processor admission operands.
    RuleAdmission(crate::rules::RuleAdmissionError),
    /// Original explicit profile request failure.
    ProfileRequest(crate::profile::ProfileRequestError),
    /// Original carrier admission counts and native composite cause.
    ViewAdmission(crate::data_view::ViewAdmissionError),
    /// Original SPARQL namespace lowering, arity or rendered-query refusal.
    SparqlCall(Box<crate::expression::SparqlCallError>),
    /// Original prepared binding or changed-row refusal.
    Binding(crate::engine::BindingRefusal),
    /// Original expression selector refusal, retaining role and native operands.
    Selector(Box<crate::free_expression::ExprSelectorError>),
    /// Original ordered RDF text-ingress diagnostics and recovery coordinates.
    Text(crate::text_ingest::TextErrors),
    /// Original invalid conformance-disallow configuration.
    Conformance(crate::report::ConformanceError),
    /// Original shared import-array boundary failure.
    ImportArrays(purrdf_core::imports::ImportArrayError),
    /// Original explicit scope binding without its required equals sign.
    ScopeBinding(crate::scope_binding::ScopeBindingError),
    /// Original native refusal while canonicalizing caller-derived output.
    Canonical(purrdf_core::CanonError),
    /// Original rule failure with the contexts observed before refusal.
    RuleExecution(Box<crate::rules::RuleExecutionError>),
    /// A recursive shapes catalog requires an explicit recursion semantics.
    Recursion(RecursionRefusal),
    /// The shapes model could not be prepared within the native stack margin.
    Preparation(PreparationRefusal),
    /// Logical capacity or physical storage refused an operation.
    Storage(purrdf_lex::allocation::StorageError),
    /// The shapes graph's `owl:imports` closure is not in hand, or the import table the
    /// caller supplied cannot be used. See [`crate::imports`].
    Imports(ShapesImportError),
    /// A shape of the shapes graph reaches a construct of the SHACL JavaScript
    /// Extensions (SHACL-JS). See [`ShaclJsRefusal`].
    ShaclJs(ShaclJsRefusal),
    /// A SHACL-SPARQL or SHACL-AF declaration of the shapes graph, or a node's
    /// `sh:message` values (`message-datatype`), violates a syntax rule, whether or not
    /// any shape reaches it. See [`IllFormedShapesGraph`].
    IllFormed(IllFormedShapesGraph),
    /// A query the engine executes with pre-bound variables violates a pre-binding
    /// restriction. See [`PrebindingViolation`].
    Prebinding(PrebindingViolation),
    /// A shape declares a SHACL-AF custom target (`sh:target`) this engine cannot
    /// compute. See [`UnsupportedTargetRefusal`].
    UnsupportedTarget(UnsupportedTargetRefusal),
    /// A `sh:SPARQLTarget`'s `sh:ask` and its `sh:select` answer two ways for one node a
    /// candidate check asked about. See [`SparqlTargetDisagreement`].
    SparqlTargetDisagreement(SparqlTargetDisagreement),
    /// The processor itself failed or was stopped, as opposed to a node expression or
    /// query failing to evaluate: a governor trip, a stop signal, a recursion bound, a
    /// query-engine failure that must propagate. See [`ProcessorFailure`].
    Processor(ProcessorFailure),
    /// Anything else: a document that does not parse, an unsupported or malformed SHACL
    /// construct, a failure during evaluation. The engine's own diagnostic.
    Invalid(String),
}

impl thin_rust_error::StructuredError for ShapesError {
    thin_rust_error::error_visit! {
        ShapeFiles(cause) => "shapes-shape-files" { "cause" => Cause(cause.as_ref()) },
        SparqlOperation(cause) => "shapes-sparql-operation" { "cause" => Cause(cause.as_ref()) },
        SparqlSyntax(cause) => "shapes-sparql-syntax" { "cause" => Cause(cause.as_ref()) },
        ResultAnnotation(cause) => "shapes-result-annotation" { "cause" => Cause(cause.as_ref()) },
        ViewAdmission(cause) => "shapes-view-admission" { "cause" => Cause(cause) },
        ProfileRequest(cause) => "shapes-profile-request" { "cause" => Cause(cause) },
        Rdf(cause) => "shapes-rdf" { "cause" => Cause(cause.as_ref()) },
        RuleTriple(cause) => "shapes-rule-triple" { "cause" => Cause(cause.as_ref()) },
        RuleAdmission(cause) => "shapes-rule-admission" { "cause" => Cause(cause) },
        Srl(cause) => "shapes-srl" { "cause" => Cause(cause.as_ref()) },
        RulesEntailment(cause) => "shapes-rules-entailment" { "cause" => Cause(cause.as_ref()) },
        RuleWellFormedness(cause) => "shapes-rule-well-formedness" { "cause" => Cause(cause) },
        SparqlCall(cause) => "shapes-sparql-call" { "cause" => Cause(cause.as_ref()) },
        Binding(cause) => "shapes-binding" { "cause" => Cause(cause) },
        Selector(cause) => "shapes-selector" { "cause" => Cause(cause.as_ref()) },
        Text(cause) => "shapes-text" { "cause" => Cause(cause) },
        Conformance(cause) => "shapes-conformance" { "cause" => Cause(cause) },
        ImportArrays(cause) => "shapes-import-arrays" { "cause" => Cause(cause) },
        ScopeBinding(cause) => "shapes-scope-binding" { "cause" => Cause(cause) },
        Canonical(cause) => "shapes-canonical" { "cause" => Cause(cause) },
        RuleExecution(cause) => "shapes-rule-execution" { "cause" => Cause(cause.as_ref()) },
        Recursion(cause) => "shapes-recursion" { "cause" => Cause(cause) },
        Preparation(cause) => "shapes-preparation" { "cause" => Cause(cause) },
        Storage(cause) => "shapes-storage" { "cause" => Cause(cause) },
        Imports(cause) => "shapes-imports" { "cause" => Cause(cause) },
        ShaclJs(cause) => "shapes-shacl-js" { "cause" => Cause(cause) },
        IllFormed(cause) => "shapes-ill-formed" { "cause" => Cause(cause) },
        Prebinding(cause) => "shapes-prebinding" { "cause" => Cause(cause) },
        UnsupportedTarget(cause) => "shapes-unsupported-target" { "cause" => Cause(cause) },
        SparqlTargetDisagreement(cause) => "shapes-sparql-target-disagreement" { "cause" => Cause(cause) },
        Processor(cause) => "shapes-processor" { "cause" => Cause(cause) },
        Invalid(message) => "shapes-invalid" { "message" => Text(message) },
    }
}

impl ShapesError {
    /// Actual contexts retained by a failed rule execution.
    #[must_use]
    pub const fn execution_coordinates(&self) -> Option<&crate::rules::RuleCoordinates> {
        match self {
            Self::RuleExecution(error) => Some(&error.coordinates),
            _ => None,
        }
    }
    /// Add evaluation context to a textual diagnostic while retaining typed refusals.
    pub(crate) fn context(self, prefix: &str) -> Self {
        match self {
            Self::Invalid(message) => Self::Invalid(format!("{prefix}{message}")),
            error => error,
        }
    }

    /// The import refusal, when this is one.
    #[must_use]
    pub const fn as_imports(&self) -> Option<&ShapesImportError> {
        match self {
            Self::RulesEntailment(cause) => cause.as_imports(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_imports(),
                None => None,
            },
            Self::Imports(error) => Some(error),
            Self::ShaclJs(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }

    /// The SHACL-JS refusal, when this is one.
    #[must_use]
    pub const fn as_shacl_js(&self) -> Option<&ShaclJsRefusal> {
        match self {
            Self::RulesEntailment(cause) => cause.as_shacl_js(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_shacl_js(),
                None => None,
            },
            Self::ShaclJs(refusal) => Some(refusal),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }

    /// The syntax-rule refusal, when this is one.
    #[must_use]
    pub const fn as_ill_formed(&self) -> Option<&IllFormedShapesGraph> {
        match self {
            Self::RulesEntailment(cause) => cause.as_ill_formed(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_ill_formed(),
                None => None,
            },
            Self::IllFormed(refusal) => Some(refusal),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::ShaclJs(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }

    /// The unsupported-custom-target refusal, when this is one.
    #[must_use]
    pub const fn as_unsupported_target(&self) -> Option<&UnsupportedTargetRefusal> {
        match self {
            Self::RulesEntailment(cause) => cause.as_unsupported_target(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_unsupported_target(),
                None => None,
            },
            Self::UnsupportedTarget(refusal) => Some(refusal),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::ShaclJs(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }

    /// The `sh:ask` / `sh:select` disagreement refusal, when this is one.
    #[must_use]
    pub const fn as_sparql_target_disagreement(&self) -> Option<&SparqlTargetDisagreement> {
        match self {
            Self::RulesEntailment(cause) => cause.as_sparql_target_disagreement(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_sparql_target_disagreement(),
                None => None,
            },
            Self::SparqlTargetDisagreement(refusal) => Some(refusal),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::ShaclJs(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }

    /// The pre-binding refusal, when this is one.
    #[must_use]
    pub const fn as_prebinding(&self) -> Option<&PrebindingViolation> {
        match self {
            Self::RulesEntailment(cause) => cause.as_prebinding(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_prebinding(),
                None => None,
            },
            Self::Prebinding(violation) => Some(violation),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::Preparation(_)
            | Self::ShaclJs(_)
            | Self::IllFormed(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::Processor(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }
}

/// Who a failure belongs to, for a caller that must decide whether the failure is the
/// answer to ONE evaluation or the end of the whole run. See [`ShapesError::failure_class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// A node expression, function body or query evaluated to a failure: an arity or
    /// list-argument cardinality mismatch, a type error, a non-boolean where a boolean is
    /// required, a body that produced the wrong number of nodes. SHACL 1.2 SPARQL
    /// Extensions, "Evaluation of Custom SPARQL Functions": "if the evaluation produces an
    /// evaluation failure, the result of the SPARQL function call is an error".
    Evaluation,
    /// The processor failed or was stopped: storage refusal, governor trip, stop signal,
    /// recursion bound, a query-engine failure that must propagate. No verdict, and no
    /// SPARQL error value, can be computed from such a run, so it ends the validation.
    Processor,
    /// A typed refusal of the shapes graph itself (imports, SHACL-JS, ill-formed
    /// declaration, pre-binding restriction, unsupported target, target disagreement).
    /// Not an evaluation outcome of any one expression, so it too ends the validation.
    Refusal,
}

impl ShapesError {
    /// Whether this is an evaluation failure, a processor failure or a refusal of the
    /// shapes graph. The match is exhaustive, so a new variant must choose a class.
    ///
    /// [`Self::Invalid`] holds the evaluation failures, and what else a `String` error
    /// converts into: arity, list-argument cardinality, an unresolvable shape argument, a
    /// wrong node count, a malformed value, and query text a SHACL body supplied that the
    /// engine refuses with a non-propagating diagnostic code. It must NOT hold a failure
    /// of the processor: storage refusal, governor trip, stop signal, recursion bound,
    /// internal defect and propagating query-engine failure are [`Self::Storage`] or
    /// [`Self::Processor`].
    #[must_use]
    pub const fn failure_class(&self) -> FailureClass {
        match self {
            Self::Invalid(_)
            | Self::ScopeBinding(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::SparqlCall(_) => FailureClass::Evaluation,
            Self::SparqlOperation(error) => error.failure_class(),
            Self::ShapeFiles(error) => error.failure_class(),
            Self::ImportArrays(error) => {
                if error.storage_error().is_some() {
                    FailureClass::Processor
                } else {
                    FailureClass::Evaluation
                }
            }
            Self::Preparation(
                PreparationRefusal::UnsupportedEntailment { .. }
                | PreparationRefusal::IncompatibleEntailmentSelection { .. },
            ) => FailureClass::Refusal,
            Self::Storage(_) | Self::Canonical(_) | Self::Processor(_) | Self::Preparation(_) => {
                FailureClass::Processor
            }
            Self::ViewAdmission(_) => FailureClass::Processor,
            Self::Srl(cause) => cause.failure_class(),
            Self::RulesEntailment(cause) => cause.failure_class(),
            Self::RuleExecution(error) => error.failure_class(),
            Self::Imports(_)
            | Self::Recursion(_)
            | Self::ShaclJs(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_) => FailureClass::Refusal,
        }
    }

    /// An internal defect: an invariant of the processor was violated (a lowering that
    /// does not match its expression, a function whose body was never installed). Not an
    /// outcome of evaluating any input, so it is a [`ProcessorFailure::Internal`].
    pub(crate) fn internal(what: impl Into<String>) -> Self {
        Self::Processor(ProcessorFailure::Internal { what: what.into() })
    }

    /// The processor failure, when this is one.
    #[must_use]
    pub const fn as_processor(&self) -> Option<&ProcessorFailure> {
        match self {
            Self::RulesEntailment(cause) => cause.as_processor(),
            Self::RuleExecution(error) => match error.original_shapes() {
                Some(cause) => cause.as_processor(),
                None => None,
            },
            Self::Processor(failure) => Some(failure),
            Self::Imports(_)
            | Self::Preparation(_)
            | Self::Recursion(_)
            | Self::ShaclJs(_)
            | Self::IllFormed(_)
            | Self::Prebinding(_)
            | Self::UnsupportedTarget(_)
            | Self::SparqlTargetDisagreement(_)
            | Self::Storage(_)
            | Self::Canonical(_)
            | Self::ScopeBinding(_)
            | Self::ImportArrays(_)
            | Self::Conformance(_)
            | Self::Text(_)
            | Self::Selector(_)
            | Self::Binding(_)
            | Self::ShapeFiles(_)
            | Self::SparqlOperation(_)
            | Self::SparqlSyntax(_)
            | Self::ResultAnnotation(_)
            | Self::ViewAdmission(_)
            | Self::ProfileRequest(_)
            | Self::Rdf(_)
            | Self::RuleTriple(_)
            | Self::RuleAdmission(_)
            | Self::RuleWellFormedness(_)
            | Self::Srl(_)
            | Self::SparqlCall(_)
            | Self::Invalid(_) => None,
        }
    }
}

/// A failure of the processor rather than of an evaluation.
///
/// Each variant is a way the run cannot continue whatever the expression under
/// evaluation means, so none of them may be folded into a SPARQL error value or an
/// unbound variable.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProcessorFailure {
    /// The datatype of the evaluator's NOW literal is invalid.
    NowDatatype(Box<purrdf_sparql_algebra::ParseError>),
    /// The stack floor needed for a processing frame could not be measured.
    UnknownStackFloor {
        /// The processing operation whose next frame was refused.
        construct: &'static str,
        /// The original stack floor read error.
        cause: purrdf_stack::FloorError,
    },
    /// Evaluating a node expression would enter the physical stack margin.
    ExpressionStackMargin,
    /// Calling an original custom function would enter the physical stack margin.
    CallStackMargin {
        /// Original function IRI.
        iri: String,
    },
    /// A shape re-entry would enter the physical stack margin.
    ReentryStackMargin {
        /// Original native shape identity.
        shape: Box<crate::term::Term>,
    },
    /// Validating an original shape would enter the physical stack margin.
    ValidationStackMargin {
        /// Original native shape identity.
        shape: Box<crate::term::Term>,
    },
    /// A SPARQL query exhausted an execution governor (fuel, rows, cells, scratch, UDF
    /// depth, remote requests) or was refused at admission.
    Governor(purrdf_core::governor::TrippedGovernor),
    /// The host's stop signal fired between two evaluations.
    Stopped(purrdf_core::governor::StopCause),
    /// A relation the query invoked declared its index was not whole.
    IncompleteRelation {
        /// Each relation IRI with the reason it gave.
        relations: Vec<IncompleteRelation>,
    },
    /// A custom function's re-entry depth bound was reached.
    CallDepth {
        /// The function IRI whose call crossed the bound.
        iri: String,
        /// The bound.
        limit: u32,
    },
    /// A node-expression tree nested past the structural bound.
    ExpressionDepth {
        /// The depth that was refused.
        depth: u32,
        /// The bound.
        limit: u32,
    },
    /// Nested filter/exists validation crossed the processor's recursion bound.
    ValidationDepth {
        /// The original shape at the refused re-entry.
        shape: crate::term::Term,
        /// The depth that was refused.
        depth: u32,
        /// The bound.
        limit: u32,
    },
    /// A `(shape, focus)` pair re-entered itself.
    ReentryCycle {
        /// The original shape identity.
        shape: crate::term::Term,
        /// The original focus node.
        focus: Box<crate::term::Term>,
    },
    /// An invariant of the processor itself was violated: a validation-plan lowering that
    /// does not describe the expression beside it, or a custom function whose body was never
    /// installed. A defect in the engine, never in the data or the shapes graph, so it is
    /// never an evaluation failure.
    Internal {
        /// The engine's diagnostic.
        what: String,
    },
    /// The evaluator diagnostic could not acquire shared ownership.
    RuleCoordinateStorage(purrdf_lex::allocation::SharedAllocError),
    /// Rule coordinate recording failed during program binding or publication.
    RuleCoordinates {
        /// The original evaluator invariant failure.
        cause: purrdf_lex::allocation::Shared<purrdf_sparql_eval::EvalError>,
    },
    /// The dated query law refused a query. The refusal is also recorded on the request's
    /// law runtime, which the dated entry re-reports as the typed cause; the call that met it
    /// has no SPARQL-error reading, because the query was never admitted to run.
    Admission {
        /// The original dated-law refusal, shared by retained failures.
        cause: std::sync::Arc<crate::profile::AdmissionRefusal>,
    },
    /// The query engine failed with a diagnostic whose stable code requires
    /// propagation (execution, storage, resource and invariant failures; see
    /// `EvalError::diagnostic_requires_propagation`).
    Query {
        /// The original diagnostic, including native cause and source location.
        cause: std::sync::Arc<purrdf_core::RdfDiagnostic>,
    },
}

/// A relation's original incompleteness declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteRelation {
    /// The registered relation IRI.
    pub iri: String,
    /// The verbatim reason declared by the relation cursor.
    pub reason: purrdf_lex::allocation::SharedText,
}

impl thin_rust_error::StructuredError for IncompleteRelation {
    thin_rust_error::error_visit! {
        @record self { iri, reason } => "shapes-incomplete-relation" {
            "iri" => Identifier(&self.iri), "reason" => Message(&self.reason),
        }
    }
}

impl ProcessorFailure {
    pub(crate) fn check_stack(
        construct: &'static str,
        exhausted: impl FnOnce() -> Self,
    ) -> Result<(), ShapesError> {
        purrdf_stack::check_margin().map_err(|refusal| {
            refusal
                .floor_error()
                .map_or_else(exhausted, |cause| Self::UnknownStackFloor {
                    construct,
                    cause,
                })
                .into()
        })
    }
}

impl thin_rust_error::StructuredError for ProcessorFailure {
    thin_rust_error::error_visit! {
        UnknownStackFloor { construct, cause } => "shapes-processor-stack-floor" { "construct" => Code(construct), "cause" => Cause(cause) },
        ExpressionStackMargin => "shapes-processor-expression-stack" {},
        NowDatatype(cause)=>"shapes-processor-now-datatype"{"cause"=>Cause(cause.as_ref())},
        CallStackMargin { iri } => "shapes-processor-call-stack" { "iri" => Identifier(iri) },
        ReentryStackMargin { shape } => "shapes-processor-reentry-stack" { "shape" => Record(shape.as_ref()) },
        ValidationStackMargin { shape } => "shapes-processor-validation-stack" { "shape" => Record(shape.as_ref()) },
        Governor(cause) => "shapes-processor-governor" { "cause" => Cause(cause) },
        Stopped(cause) => "shapes-processor-stopped" { "cause" => Cause(cause) },
        IncompleteRelation { relations } => "shapes-processor-incomplete-relation" {
            "relations" => List(relations.iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
        },
        CallDepth { iri, limit } => "shapes-processor-call-depth" {
            "iri" => Identifier(iri), "limit" => Unsigned(u128::from(*limit)),
        },
        ExpressionDepth { depth, limit } => "shapes-processor-expression-depth" {
            "depth" => Unsigned(u128::from(*depth)), "limit" => Unsigned(u128::from(*limit)),
        },
        ValidationDepth { shape, depth, limit } => "shapes-processor-validation-depth" {
            "shape" => Record(shape), "depth" => Unsigned(u128::from(*depth)),
            "limit" => Unsigned(u128::from(*limit)),
        },
        ReentryCycle { shape, focus } => "shapes-processor-reentry-cycle" {
            "shape" => Record(shape), "focus" => Record(focus.as_ref()),
        },
        Internal { what } => "shapes-processor-internal" { "what" => Text(what) },
        RuleCoordinateStorage(cause)=>"shapes-processor-rule-coordinate-storage"{"cause"=>Cause(cause)},
        RuleCoordinates { cause } => "shapes-processor-rule-coordinates" { "cause" => Cause(cause.as_ref()) },
        Admission { cause } => "shapes-processor-admission" { "cause" => Cause(cause.as_ref()) },
        Query { cause } => "shapes-processor-query" { "cause" => Cause(cause.as_ref()) },
    }
}

impl fmt::Display for ProcessorFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownStackFloor { construct, cause } => {
                write!(f, "{construct} could not measure its stack floor: {cause}")
            }
            Self::ExpressionStackMargin => {
                f.write_str("node expression evaluation exhausted its stack margin")
            }
            Self::CallStackMargin { iri } => write!(
                f,
                "custom node-expression function <{iri}> exhausted its stack margin"
            ),
            Self::ReentryStackMargin { shape } => write!(
                f,
                "SHACL node-expression re-entry exhausted its stack margin at shape {shape}"
            ),
            Self::ValidationStackMargin { shape } => write!(
                f,
                "SHACL validation exhausted its stack margin at shape {shape}"
            ),
            Self::Governor(tripped) => write!(
                f,
                "validation budget exhausted: {tripped}; a conformance verdict cannot be \
                 computed from a truncated solution bag"
            ),
            Self::Stopped(cause) => write!(
                f,
                "validation stopped between evaluations ({cause:?}); a conformance verdict \
                 cannot be computed from a validation that did not finish"
            ),
            Self::IncompleteRelation { relations } => {
                f.write_str("a relation this query invoked declares its index was not whole (")?;
                for (index, relation) in relations.iter().enumerate() {
                    if index != 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "<{}>: {}", relation.iri, relation.reason)?;
                }
                f.write_str(
                    "); a conformance verdict cannot be computed over an index that was not whole",
                )
            }
            Self::CallDepth { iri, limit } => write!(
                f,
                "custom node-expression function <{iri}> re-entry depth exceeded ({limit}): \
                 the call chain is recursive and has been refused rather than allowed to \
                 exhaust the native stack"
            ),
            Self::ExpressionDepth { depth, limit } => write!(
                f,
                "node expression nesting depth exceeded ({depth} > {limit}): the expression \
                 tree is nested past the structural limit"
            ),
            Self::ValidationDepth {
                shape,
                depth,
                limit,
            } => write!(
                f,
                "SHACL validation recursion depth exceeded ({depth} > {limit}) at shape \
                 {shape}: a cyclic sh:filterShape / sh:exists reference"
            ),
            Self::ReentryCycle { shape, focus } => write!(
                f,
                "recursive node expression detected: shape {shape} re-entered for focus {focus}"
            ),
            Self::Internal { what } => f.write_str(what),
            Self::NowDatatype(cause) => {
                write!(f, "NOW() returned an invalid datatype IRI: {cause}")
            }
            Self::RuleCoordinateStorage(cause) => cause.fmt(f),
            Self::RuleCoordinates { cause } => cause.fmt(f),
            Self::Admission { cause } => cause.fmt(f),
            Self::Query { cause } => write!(f, "query evaluation error: {cause}"),
        }
    }
}

impl std::error::Error for ProcessorFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnknownStackFloor { cause, .. } => Some(cause),
            Self::RuleCoordinateStorage(cause) => Some(cause),
            Self::RuleCoordinates { cause } => Some(cause.as_ref()),
            Self::NowDatatype(cause) => Some(cause.as_ref()),
            Self::Admission { cause } => Some(cause.as_ref()),
            Self::Query { cause } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for ShapesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SparqlOperation(error) => error.fmt(f),
            Self::SparqlSyntax(error) => error.fmt(f),
            Self::ResultAnnotation(error) => error.fmt(f),
            Self::ShapeFiles(error) => error.fmt(f),
            Self::Srl(cause) => cause.fmt(f),
            Self::RulesEntailment(cause) => write!(
                f,
                "the sh:entailment regime could not execute the rules: {cause}"
            ),
            Self::ImportArrays(error) => error.fmt(f),
            Self::ScopeBinding(error) => error.fmt(f),
            Self::RuleExecution(error) => error.fmt(f),
            Self::Preparation(refusal) => refusal.fmt(f),
            Self::Recursion(refusal) => refusal.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::Canonical(error) => error.fmt(f),
            Self::Imports(error) => error.fmt(f),
            Self::ShaclJs(refusal) => refusal.fmt(f),
            Self::IllFormed(refusal) => refusal.fmt(f),
            Self::Prebinding(violation) => violation.fmt(f),
            Self::UnsupportedTarget(refusal) => refusal.fmt(f),
            Self::SparqlTargetDisagreement(refusal) => refusal.fmt(f),
            Self::Processor(failure) => failure.fmt(f),
            Self::Invalid(message) => f.write_str(message),
            Self::Conformance(error) => error.fmt(f),
            Self::Text(error) => error.fmt(f),
            Self::Binding(error) => error.fmt(f),
            Self::ViewAdmission(error) => error.fmt(f),
            Self::ProfileRequest(error) => error.fmt(f),
            Self::Rdf(error) => error.fmt(f),
            Self::RuleTriple(error) => error.fmt(f),
            Self::RuleAdmission(error) => error.fmt(f),
            Self::RuleWellFormedness(error) => error.fmt(f),
            Self::SparqlCall(error) => error.fmt(f),
            Self::Selector(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ShapesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SparqlOperation(error) => Some(error.as_ref()),
            Self::SparqlSyntax(error) => Some(error.as_ref()),
            Self::ResultAnnotation(error) => Some(error.as_ref()),
            Self::ShapeFiles(error) => Some(error.as_ref()),
            Self::Srl(cause) => Some(cause.as_ref()),
            Self::RulesEntailment(cause) => Some(cause.as_ref()),
            Self::ImportArrays(error) => Some(error),
            Self::ScopeBinding(error) => Some(error),
            Self::RuleExecution(error) => Some(error.as_ref()),
            Self::Preparation(refusal) => Some(refusal),
            Self::Recursion(refusal) => Some(refusal),
            Self::Storage(error) => Some(error),
            Self::Canonical(error) => Some(error),
            Self::Imports(error) => Some(error),
            Self::ShaclJs(refusal) => Some(refusal),
            Self::IllFormed(refusal) => Some(refusal),
            Self::Prebinding(violation) => Some(violation),
            Self::UnsupportedTarget(refusal) => Some(refusal),
            Self::SparqlTargetDisagreement(refusal) => Some(refusal),
            Self::Processor(failure) => Some(failure),
            Self::Invalid(_) => None,
            Self::Conformance(error) => Some(error),
            Self::Text(error) => Some(error),
            Self::Binding(error) => Some(error),
            Self::ViewAdmission(error) => Some(error),
            Self::ProfileRequest(error) => Some(error),
            Self::Rdf(error) => Some(error.as_ref()),
            Self::RuleTriple(error) => Some(error.as_ref()),
            Self::RuleAdmission(error) => Some(error),
            Self::RuleWellFormedness(error) => Some(error),
            Self::SparqlCall(error) => Some(error.as_ref()),
            Self::Selector(error) => Some(error.as_ref()),
        }
    }
}

/// The authored location and RDF terms of a refused Recommendation form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecommendationOccurrence {
    /// The shape or executable declaration that owns the occurrence.
    pub shape: crate::term::Term,
    /// The RDF value in that role.
    pub value: crate::term::Term,
    /// An authored location rather than a parser-assigned blank label.
    pub location: String,
}

/// A preparation refusal, distinct from malformed shapes and nonconformance.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreparationRefusal {
    /// An authored expression was lowered using the other dated grammar.
    IncompatibleNodeExpressionGrammar(crate::profile::ShaclProfile),
    /// Replay found a source role that does not match the retained execution model.
    IncompatibleNativeRole {
        /// The exact requested law.
        profile: crate::profile::ShaclProfile,
        /// The source shape, rule, or function that owns the role.
        node: std::sync::Arc<crate::term::Term>,
        /// The IRI of the native declaration or parameter.
        term: &'static str,
    },
    /// A selected recursive execution lacks a proved original dependency scope.
    UnqualifiedRecursion(crate::recursion::ClosedRecursionRefusal),
    /// The original native workspace admission or allocation refusal.
    Storage(purrdf_lex::allocation::StorageError),
    /// A custom call has no declaration in its retained model domain.
    UnknownFunction(crate::term::NamedNode),
    /// A function IRI has distinct declarations in one model or preparation.
    DuplicateFunction(crate::term::NamedNode),
    /// A retained declaration has no installed body.
    MissingFunctionBody(crate::term::NamedNode),
    /// A computed shape reference has no retained model domain.
    UnboundModel,
    /// A computed shape reference outlived its retained definition table.
    ExpiredIndex,
    /// A computed shape reference names another model's definition table.
    ForeignIndex,
    /// A recursive lowering or model-codec frame would enter the stack margin.
    StackMargin {
        /// Original construct the walk refused to enter.
        construct: &'static str,
    },
    /// The native stack floor could not be measured before entering a frame.
    UnknownStackFloor {
        /// Original construct the walk refused to enter.
        construct: &'static str,
        /// The error returned by the original floor read.
        cause: purrdf_stack::FloorError,
    },
    /// Two catalog definitions declare the same identity.
    DuplicateDefinition(std::sync::Arc<crate::term::Term>),
    /// A definition owns a catalog instead of being a bare catalog member.
    OwningDefinition(std::sync::Arc<crate::term::Term>),
    /// A reference was used outside an owning catalog root.
    UnboundReference,
    /// A catalog reference names no definition in that catalog.
    UnknownReference(std::sync::Arc<crate::term::Term>),
    /// A property edge names a catalog definition that is not a property shape.
    ExpectedProperty(std::sync::Arc<crate::term::Term>),
    /// A model's definition cell was installed more than once.
    InitializedIndex,
    /// The retained model omits Core conditions or their definitions under the requested law.
    MissingValidationConditions(crate::profile::ShaclProfile),
    /// The requested law cannot execute the retained model's Core conditions.
    UnsupportedValidationConditions(crate::profile::ShaclProfile),
    /// The requested law does not support an authored or programmatic entailment regime.
    UnsupportedEntailment {
        /// Shapes graph declaration subject, when the regime came from RDF.
        subject: Option<std::sync::Arc<crate::term::Term>>,
        /// The declared entailment value, or the regime selected in a programmatic model.
        regime: std::sync::Arc<crate::term::Term>,
        /// The requested validation law.
        profile: crate::profile::ShaclProfile,
        /// Whether the refused regime is a named rule set.
        named_rule_set: bool,
    },
    /// The retained model and the requested law select different rule sets.
    IncompatibleEntailmentSelection {
        /// Shapes graph declaration subject.
        subject: std::sync::Arc<crate::term::Term>,
        /// The authored entailment value whose interpretation changed.
        regime: std::sync::Arc<crate::term::Term>,
        /// The requested validation law.
        profile: crate::profile::ShaclProfile,
    },
    /// An active form is ill-formed under the selected Recommendation.
    InvalidRecommendationForm {
        /// The exact selected law.
        profile: crate::profile::ShaclProfile,
        /// The parameter or expression-head IRI at the occurrence.
        predicate: &'static str,
        /// Its owner, authored location and RDF value.
        occurrence: std::sync::Arc<RecommendationOccurrence>,
        /// The normative source and section governing the form.
        section: &'static str,
        /// The form admitted in that role.
        expected: &'static str,
    },
    /// The requested law executes a contextual form missing from the retained model.
    MissingContextualExecution {
        /// The exact selected law.
        profile: crate::profile::ShaclProfile,
        /// The original shape or rule whose role is missing.
        node: std::sync::Arc<crate::term::Term>,
        /// The IRI naming that role.
        term: &'static str,
    },
    /// The retained model has different constraint-parameter annotation effects.
    IncompatibleConstraintParameterAnnotations {
        /// The shape whose asserted constraint would execute differently.
        shape: std::sync::Arc<crate::term::Term>,
        /// The requested profile under which the source was read again.
        profile: crate::profile::ShaclProfile,
    },
}

const ENTAILMENT_SECTION: &str = "Relationship between SHACL and RDFS inferencing";

impl PreparationRefusal {
    pub(crate) fn unsupported_entailment(
        subject: Option<crate::term::Term>,
        regime: crate::term::Term,
        profile: crate::profile::ShaclProfile,
        named_rule_set: bool,
    ) -> ShapesError {
        Self::UnsupportedEntailment {
            subject: subject.map(std::sync::Arc::new),
            regime: std::sync::Arc::new(regime),
            profile,
            named_rule_set,
        }
        .into()
    }

    pub(crate) const fn stack_guard(
        construct: &'static str,
        refusal: purrdf_stack::MarginRefusal,
    ) -> Self {
        match refusal.floor_error() {
            Some(cause) => Self::UnknownStackFloor { construct, cause },
            None => Self::StackMargin { construct },
        }
    }

    /// Stop a model-inspection walk at its first refusal or physical stack bound.
    pub(crate) fn admit_walk(refusal: &mut Option<Self>) -> bool {
        if refusal.is_some() {
            return false;
        }
        if let Err(cause) = purrdf_stack::check_margin() {
            *refusal = Some(Self::stack_guard("SHACL model inspection", cause));
            return false;
        }
        true
    }
}

impl fmt::Display for PreparationRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleNodeExpressionGrammar(profile) => write!(out, "the retained node-expression grammar does not match {profile}; reparse the original shapes with that profile or rebuild a product that carries those sources"),
            Self::IncompatibleNativeRole { profile, node, term } => write!(
                out,
                "the retained native role <{term}> at {node} does not match {profile}; reparse the original shapes or rebuild the product under that profile"
            ),
            Self::UnqualifiedRecursion(refusal) => refusal.fmt(out),
            Self::Storage(error) => error.fmt(out),
            Self::UnknownFunction(iri) => write!(out, "custom function {iri} has no declaration in the retained model; keep the exported model owner with its expression"),
            Self::DuplicateFunction(iri) => write!(out, "custom function {iri} has distinct declarations; retain one original declaration per function IRI"),
            Self::MissingFunctionBody(iri) => write!(out, "custom function {iri} has no installed body; link its declaration before preparation"),
            Self::UnboundModel => out.write_str("computed shape reference has no retained model; keep its exported owning root"),
            Self::ExpiredIndex => out.write_str("computed shape reference outlived its definition table; keep its exported owning root"),
            Self::ForeignIndex => out.write_str("computed shape reference names a different model's definition table"),
            Self::StackMargin { .. } => out.write_str("SHACL preparation exhausted its stack margin; flatten the model or prepare it on a larger stack"),
            Self::UnknownStackFloor { construct, cause } => write!(out, "{construct} could not measure its stack floor: {cause}"),
            Self::DuplicateDefinition(id) => write!(out, "duplicate shape definition {id}; provide one definition per RDF identity"),
            Self::OwningDefinition(id) => write!(out, "catalog definition {id} already owns a catalog; provide bare definitions"),
            Self::UnboundReference => out.write_str("a shape identity reference has no catalog; obtain an owning root through ModelOwner::root"),
            Self::UnknownReference(id) => write!(out, "shape reference {id} has no catalog definition; provide its definition"),
            Self::ExpectedProperty(id) => write!(out, "property reference {id} does not name a property-shape definition; provide a shape with its own sh:path"),
            Self::InitializedIndex => out.write_str("model definitions were already installed; link the original model exactly once"),
            Self::MissingValidationConditions(profile) => write!(out, "the retained model omits sh:condition definitions required by {}; rebuild the prepared product or reparse the shapes graph with the selected profile", profile.id()),
            Self::UnsupportedValidationConditions(profile) => write!(out, "sh:condition on shapes is not admitted by {}", profile.id()),
            Self::UnsupportedEntailment { subject, regime, profile, named_rule_set } => {
                if let Some(subject) = subject {
                    write!(out, "{subject} ")?;
                }
                write!(
                    out,
                    "sh:entailment {regime} is an unsupported entailment regime under {profile}. \
                     SHACL Core ({ENTAILMENT_SECTION}) requires a failure for an unsupported regime."
                )?;
                if *named_rule_set {
                    write!(
                        out,
                        " SHACL 1.2 defines sh:RulesEntailment, but named rule sets as \
                         sh:entailment values require {} or later, or the compatibility law.",
                        crate::profile::ShaclProfile::ED_20261016
                    )?;
                } else if profile.is_shacl12()
                    && matches!(regime.as_ref(), crate::term::Term::NamedNode(iri)
                        if iri.as_str() == crate::model::sh::RULES)
                {
                    out.write_str(
                        " The compatibility alias selects all rules only under the compatibility law. \
                         Use sh:RulesEntailment to select all rules in SHACL 1.2."
                    )?;
                } else if profile.reads_editors_draft_semantics() {
                    out.write_str(
                        " To use a named rule set as an entailment regime, \
                         declare a SHACL instance of sh:RuleSet."
                    )?;
                }
                Ok(())
            }
            Self::IncompatibleEntailmentSelection { subject, regime, profile } => write!(out, "{subject} sh:entailment {regime} selects different rules under {profile} than in the retained model. Rebuild from the retained shapes graph under the requested profile."),
            Self::InvalidRecommendationForm { profile, occurrence, section, expected, .. } => {
                let RecommendationOccurrence { value, location, .. } = occurrence.as_ref();
                write!(out, "{}: {location} has ", profile.id())?;
                if matches!(value, crate::term::Term::BlankNode(_)) {
                    out.write_str("a blank-node value")?;
                } else {
                    write!(out, "value {value}")?;
                }
                write!(out, "; {section} requires {expected}")
            }
            Self::MissingContextualExecution { profile, node, term } => write!(
                out,
                "the retained model omits the executable role of <{term}> at {node} under {}; rebuild the prepared product or reparse the shapes graph with the selected profile",
                profile.id()
            ),
            Self::IncompatibleConstraintParameterAnnotations { shape, profile } => write!(out, "the retained constraints of {shape} disagree with the annotation law of {}; rebuild the prepared product or reparse the shapes graph with the selected profile", profile.id()),
        }
    }
}

impl thin_rust_error::StructuredError for PreparationRefusal {
    thin_rust_error::error_visit! {
        IncompatibleNodeExpressionGrammar(profile) => "shapes-preparation-node-expression-grammar" { "profile" => Text(profile.id()) },
        IncompatibleNativeRole { profile, node, term } => "shapes-preparation-native-role" {
            "profile" => Record(profile), "node" => Record(node.as_ref()), "term" => Identifier(term)
        },
        UnqualifiedRecursion(cause) => "shapes-preparation-unqualified-recursion" { "cause" => Cause(cause) },
        Storage(cause) => "shapes-preparation-storage" { "cause" => Cause(cause) },
        UnknownFunction(iri) => "shapes-preparation-unknown-function" { "iri" => Identifier(iri.as_str()) },
        DuplicateFunction(iri) => "shapes-preparation-duplicate-function" { "iri" => Identifier(iri.as_str()) },
        MissingFunctionBody(iri) => "shapes-preparation-missing-function-body" { "iri" => Identifier(iri.as_str()) },
        UnboundModel => "shapes-preparation-unbound-model" {},
        ExpiredIndex => "shapes-preparation-expired-index" {},
        ForeignIndex => "shapes-preparation-foreign-index" {},
        StackMargin { construct } => "shapes-preparation-stack-margin" { "construct" => Text(construct) },
        UnknownStackFloor { construct, cause } => "shapes-preparation-stack-floor" { "construct" => Text(construct), "cause" => Cause(cause) },
        DuplicateDefinition(term) => "shapes-preparation-duplicate-definition" { "term" => Record(term.as_ref()) },
        OwningDefinition(term) => "shapes-preparation-owning-definition" { "term" => Record(term.as_ref()) },
        UnboundReference => "shapes-preparation-unbound-reference" {},
        UnknownReference(term) => "shapes-preparation-unknown-reference" { "term" => Record(term.as_ref()) },
        ExpectedProperty(term) => "shapes-preparation-expected-property" { "term" => Record(term.as_ref()) },
        InitializedIndex => "shapes-preparation-initialized-index" {},
        MissingValidationConditions(profile) => "shapes-preparation-missing-validation-conditions" { "profile" => Record(profile) },
        UnsupportedValidationConditions(profile) => "shapes-preparation-unsupported-validation-conditions" { "profile" => Record(profile) },
        UnsupportedEntailment { subject, regime, profile, named_rule_set } => "shapes-preparation-unsupported-entailment" {
            "subject" => Value(subject.as_deref().map_or(thin_rust_error::ErrorValue::Absent,
                |value| thin_rust_error::ErrorValue::Record(value))),
            "regime" => Record(regime.as_ref()), "profile" => Record(profile),
            "named_rule_set" => Boolean(*named_rule_set), "section" => Text(ENTAILMENT_SECTION),
        },
        IncompatibleEntailmentSelection { subject, regime, profile } => "shapes-preparation-incompatible-entailment-selection" {
            "subject" => Record(subject.as_ref()), "regime" => Record(regime.as_ref()), "profile" => Record(profile),
        },
        InvalidRecommendationForm { profile, predicate, occurrence, section, expected } => "shapes-preparation-invalid-recommendation-form" {
            "profile" => Record(profile), "shape" => Record(&occurrence.shape), "predicate" => Identifier(predicate),
            "value" => Record(&occurrence.value), "location" => Text(&occurrence.location), "section" => Text(section),
            "expected" => Text(expected)
        },
        MissingContextualExecution { profile, node, term } => "shapes-preparation-missing-contextual-execution" {
            "profile" => Record(profile), "node" => Record(node.as_ref()), "term" => Identifier(term)
        },
        IncompatibleConstraintParameterAnnotations { shape, profile } => "shapes-preparation-incompatible-constraint-parameter-annotations" { "shape" => Record(shape.as_ref()), "profile" => Record(profile) },
    }
}

thin_rust_error::error_sources!(
    PreparationRefusal,
    patterns Self::Storage(cause) => cause,
    Self::UnqualifiedRecursion(cause) => cause,
    Self::UnknownStackFloor { cause, .. } => cause,
);

thin_rust_error::variant_from!(ShapesError { Preparation(PreparationRefusal) });

/// How a shape reference affects the containing constraint's truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecursionPolarity {
    /// Growing the referenced conformance relation preserves satisfaction.
    Positive,
    /// Growing the referenced conformance relation can remove satisfaction.
    Negative,
    /// The dependency can have either sign, or its truth transfer is unproved.
    Both,
    /// A where-target dependency, separate from the conformance formula.
    Target,
}

impl RecursionPolarity {
    pub(crate) const fn inverted(self) -> Self {
        match self {
            Self::Positive => Self::Negative,
            Self::Negative => Self::Positive,
            other => other,
        }
    }
}

/// One reference inside a recursive strongly connected component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RecursionDependency {
    /// Source shape, in native RDF term spelling.
    pub source: String,
    /// Referenced shape, in native RDF term spelling.
    pub target: String,
    /// Original shape/query parameter IRI, or an explicit native operation.
    pub parameter: String,
    /// The reference's role in conformance or target selection.
    pub polarity: RecursionPolarity,
}

/// Why an original recursive component cannot use the requested semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecursionRefusalReason {
    /// The request supplied no fixed-point selection.
    MissingSelection,
    /// A negative or nonmonotone dependency lies inside a recursive component.
    NonStratified {
        /// The explicitly selected law, retained in the refusal.
        semantics: crate::recursion::RecursionSemantics,
    },
    /// The run cannot admit another original focus/definition pair.
    PairLimit {
        /// Maximum pairs admitted by the request.
        limit: u64,
        /// Pairs already admitted when the next pair was refused.
        consumed: u64,
    },
    /// The run cannot start another evaluation round.
    IterationLimit {
        /// Maximum rounds admitted by the request.
        limit: u64,
        /// Rounds already consumed before this refusal.
        consumed: u64,
    },
}

/// An exact original dependency, indexed into a refusal's scoped definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScopedRecursionDependency {
    /// Original source definition index, without lexical identity folding.
    pub source: usize,
    /// Original target definition index, without lexical identity folding.
    pub target: usize,
    /// Original parameter or native operation.
    pub parameter: &'static str,
    /// Original conformance/target polarity.
    pub polarity: RecursionPolarity,
}

#[derive(Debug)]
pub(crate) struct RecursionComponent {
    pub(crate) identities: Vec<(usize, usize)>,
    pub(crate) members: Vec<String>,
    pub(crate) definitions: Vec<crate::recursion::RecursionDefinition>,
    pub(crate) edges: Vec<RecursionDependency>,
    pub(crate) scoped_edges: Vec<ScopedRecursionDependency>,
}

impl PartialEq for RecursionComponent {
    fn eq(&self, other: &Self) -> bool {
        self.members == other.members
            && self.edges == other.edges
            && self.scoped_edges == other.scoped_edges
            && self.identities == other.identities
            && self.definitions.len() == other.definitions.len()
            && self
                .definitions
                .iter()
                .zip(&other.definitions)
                .all(|(a, b)| a.definition() == b.definition() && a.kind() == b.kind())
    }
}
impl Eq for RecursionComponent {}

/// A recursive component or an original-pair/round limit refusal.
/// Component payloads are immutable; cloning retains their original allocation.
#[derive(Clone)]
pub struct RecursionRefusal {
    /// The actionable distinction between absent selection, invalid strata and work.
    pub reason: RecursionRefusalReason,
    component: Option<purrdf_lex::allocation::Shared<RecursionComponent>>,
}
impl RecursionRefusal {
    pub(crate) fn work(reason: RecursionRefusalReason) -> Self {
        Self {
            reason,
            component: None,
        }
    }
    pub(crate) fn component(
        reason: RecursionRefusalReason,
        component: RecursionComponent,
    ) -> Result<Self, purrdf_lex::allocation::StorageError> {
        Ok(Self {
            reason,
            component: Some(
                purrdf_lex::allocation::Shared::try_new(component)
                    .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?,
            ),
        })
    }
    /// Sorted distinct RDF spellings for presentation. Scoped identities are in
    /// [`Self::definitions`], including distinct occurrences with equal names.
    #[must_use]
    pub fn members(&self) -> &[String] {
        self.component.as_ref().map_or(&[], |value| &value.members)
    }
    /// Every original scoped definition, retained after its caller is dropped.
    #[must_use]
    pub fn definitions(&self) -> &[crate::recursion::RecursionDefinition] {
        self.component
            .as_ref()
            .map_or(&[], |value| &value.definitions)
    }
    /// Sorted distinct rendered edges for presentation; [`Self::scoped_edges`]
    /// preserves their exact original endpoints before lexical deduplication.
    #[must_use]
    pub fn edges(&self) -> &[RecursionDependency] {
        self.component.as_ref().map_or(&[], |value| &value.edges)
    }
    /// Every original internal edge, indexed into [`Self::definitions`].
    #[must_use]
    pub fn scoped_edges(&self) -> &[ScopedRecursionDependency] {
        self.component
            .as_ref()
            .map_or(&[], |value| &value.scoped_edges)
    }
}
impl fmt::Debug for RecursionRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("RecursionRefusal")
            .field("reason", &self.reason)
            .field("component", &self.component)
            .finish()
    }
}
impl PartialEq for RecursionRefusal {
    fn eq(&self, other: &Self) -> bool {
        self.reason == other.reason && self.component.as_deref() == other.component.as_deref()
    }
}
impl Eq for RecursionRefusal {}
impl fmt::Display for RecursionRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            RecursionRefusalReason::MissingSelection => out.write_str(
                "cyclic SHACL shape reference requires explicit recursion semantics: ",
            )?,
            RecursionRefusalReason::NonStratified { semantics } => write!(
                out,
                "{semantics:?} requires stratified SHACL recursion; this component contains negative or nonmonotone conformance dependencies: "
            )?,
            RecursionRefusalReason::PairLimit { limit, consumed } => {
                return write!(
                    out,
                    "recursive SHACL pair limit {limit} exhausted after {consumed} pairs; increase the request's max_pairs"
                );
            }
            RecursionRefusalReason::IterationLimit { limit, consumed } => {
                return write!(
                    out,
                    "recursive SHACL iteration limit {limit} exhausted after {consumed} rounds; increase the request's max_iterations"
                );
            }
        }
        for (index, member) in self.members().iter().enumerate() {
            if index != 0 {
                out.write_str(", ")?;
            }
            out.write_str(member)?;
        }
        Ok(())
    }
}

impl std::error::Error for RecursionRefusal {}

impl thin_rust_error::StructuredError for RecursionPolarity {
    thin_rust_error::error_visit! {
        Positive => "shacl-recursion-positive" {},
        Negative => "shacl-recursion-negative" {},
        Both => "shacl-recursion-both" {},
        Target => "shacl-recursion-target" {},
    }
}

impl thin_rust_error::StructuredError for RecursionDependency {
    thin_rust_error::error_visit! {
        @record self { source, target, parameter, polarity } => "shacl-recursion-dependency" {
            "source" => Text(&self.source), "target" => Text(&self.target),
            "parameter" => Text(&self.parameter), "polarity" => Record(&self.polarity),
        }
    }
}

impl thin_rust_error::StructuredError for ScopedRecursionDependency {
    thin_rust_error::error_visit! {
        @record self { source, target, parameter, polarity } => "shacl-scoped-recursion-dependency" {
            "source" => Unsigned(self.source as u128), "target" => Unsigned(self.target as u128),
            "parameter" => Text(self.parameter), "polarity" => Record(&self.polarity),
        }
    }
}

impl thin_rust_error::StructuredError for RecursionRefusalReason {
    thin_rust_error::error_visit! {
        MissingSelection => "shacl-recursion-missing-selection" {},
        NonStratified { semantics } => "shacl-recursion-non-stratified" { "semantics" => Record(semantics) },
        PairLimit { limit, consumed } => "shacl-recursion-pair-limit" {
            "limit" => Unsigned(u128::from(*limit)), "consumed" => Unsigned(u128::from(*consumed)),
        },
        IterationLimit { limit, consumed } => "shacl-recursion-iteration-limit" {
            "limit" => Unsigned(u128::from(*limit)), "consumed" => Unsigned(u128::from(*consumed)),
        },
    }
}

impl thin_rust_error::StructuredError for RecursionRefusal {
    thin_rust_error::error_visit! {
        @record self { reason, component } => "shacl-recursion-refused" {
            "reason" => Record(&self.reason), "has_component" => Boolean(self.component.is_some()),
            "members" => List(self.members().iter().map(|value| thin_rust_error::ErrorValue::Text(value))),
            "definitions" => List(self.definitions().iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
            "edges" => List(self.edges().iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
            "scoped_edges" => List(self.scoped_edges().iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
        }
    }
}

thin_rust_error::variant_from!(ShapesError {
    ImportArrays(purrdf_core::imports::ImportArrayError),
    ScopeBinding(crate::scope_binding::ScopeBindingError),
    Storage(purrdf_lex::allocation::StorageError),
    Processor(ProcessorFailure),
});

impl From<purrdf_core::RdfDiagnostic> for ShapesError {
    fn from(error: purrdf_core::RdfDiagnostic) -> Self {
        error.storage_error().map_or_else(
            || {
                purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .boxed(error)
                    .map_or_else(Self::Storage, Self::Rdf)
            },
            Self::Storage,
        )
    }
}

impl From<purrdf_iri::IriReadError> for ShapesError {
    fn from(error: purrdf_iri::IriReadError) -> Self {
        match error {
            purrdf_iri::IriReadError::Storage(error) => Self::Storage(error),
            purrdf_iri::IriReadError::Lexical(cause) => {
                purrdf_core::RdfDiagnostic::from_iri_cause(cause).into()
            }
        }
    }
}

impl From<purrdf_core::ir::import::DatasetImportError<std::convert::Infallible>> for ShapesError {
    fn from(error: purrdf_core::ir::import::DatasetImportError<std::convert::Infallible>) -> Self {
        Self::Storage(error.into())
    }
}

/// A shapes graph refused because it uses the SHACL JavaScript Extensions.
///
/// SHACL-JS (`sh:JSConstraint`, `sh:js`, `sh:JSValidator`, `sh:JSRule`, …) is the 2017
/// Working Group Note "SHACL JavaScript Extensions", not part of SHACL 1.2, and this
/// engine has no JavaScript engine to evaluate it. A constraint it cannot evaluate is
/// refused rather than validated as if it were absent. The equivalent SHACL-SPARQL
/// constraint (`sh:sparql` with a `sh:select` query) loads.
///
/// Only a construct a shape REACHES is refused here: SHACL-JS on the shape itself
/// (`sh:js`, a SHACL-JS type), a `sh:JSTarget` or a target whose type is a
/// `sh:JSTargetType`, a `sh:JSRule` among its rules, and a call to a `sh:JSFunction` from
/// a node expression or from reachable SPARQL. A library that only DECLARES such
/// constructs — `sh:JSLibrary`s, `sh:JSFunction`s nothing calls — loads, and those
/// declarations are inert. A `sh:JSValidator` attached to a component is different: as a
/// value of `sh:validator`, `sh:nodeValidator` or `sh:propertyValidator` it violates the
/// attachment's class rule (SHACL 1.2 SPARQL Extensions: "The values of sh:validator must
/// be ASK-based validators", likewise SELECT-based for the scoped attachments), so it is
/// refused as [`ShapesError::IllFormed`] whether or not a shape reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaclJsRefusal {
    node: String,
    term: String,
    message: String,
}

impl ShaclJsRefusal {
    pub(crate) const fn new(node: String, term: String, message: String) -> Self {
        Self {
            node,
            term,
            message,
        }
    }

    /// The node that uses the term, as the engine renders a term.
    #[must_use]
    pub fn node(&self) -> &str {
        &self.node
    }

    /// The SHACL-JS term's IRI.
    #[must_use]
    pub fn term(&self) -> &str {
        &self.term
    }

    /// The engine's full diagnostic, which names the SHACL JavaScript Extensions.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ShaclJsRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ShaclJsRefusal {}

/// A shape refused because it declares a custom target this engine cannot compute.
///
/// SHACL Advanced Features, "Custom Targets": "The behavior of a SHACL engine that is
/// unable to handle a given custom target is left undefined. [...] Engines that are aware
/// of this property and cannot handle a given custom target SHOULD at least report a
/// warning." PurRDF computes a `sh:SPARQLTarget` and an instance of a declared
/// `sh:SPARQLTargetType`; any other value of `sh:target` — a node of another target type,
/// or of none — would validate the shape against focus nodes it never computed. A warning
/// beside a report would still be a report about fewer focus nodes than the shape names,
/// so PurRDF refuses the shapes graph instead, which is stronger than the warning the
/// specification asks for. (A SHACL-JS target is refused as [`ShapesError::ShaclJs`].)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedTargetRefusal {
    shape: String,
    target: String,
    message: String,
}

impl UnsupportedTargetRefusal {
    pub(crate) const fn new(shape: String, target: String, message: String) -> Self {
        Self {
            shape,
            target,
            message,
        }
    }

    /// The shape that declares the target, as the engine renders a term.
    #[must_use]
    pub fn shape(&self) -> &str {
        &self.shape
    }

    /// The `sh:target` value, as the engine renders a term.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.target
    }

    /// The engine's full diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for UnsupportedTargetRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UnsupportedTargetRefusal {}

/// A `sh:SPARQLTarget` whose `sh:ask` and `sh:select` disagree about a node.
///
/// SHACL Advanced Features §3.1 gives a SPARQL-based target two queries. The SELECT
/// defines the target: its `this` bindings are the target nodes. The optional ASK answers
/// the same question for one node: "A SHACL engine can then determine whether a given
/// shape applies to a given node by executing the ASK query with the variable this
/// pre-bound to the node. If the ASK query evaluates to true then the node is in the target
/// of the shape." Both are the author's statement of ONE target, so a candidate check — which
/// decides a given node by the ASK rather than enumerating the SELECT — confirms the ASK's
/// answer against the SELECT's result set for the same data graph. When they disagree the
/// target has no single meaning, and a verdict computed from either answer would differ
/// from a whole-graph validation of the same node; the check is refused instead, naming
/// the shape, the target (by its two queries), the node and both answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparqlTargetDisagreement {
    shape: String,
    ask: String,
    select: String,
    node: String,
    asked: bool,
}

impl SparqlTargetDisagreement {
    pub(crate) const fn new(
        shape: String,
        ask: String,
        select: String,
        node: String,
        asked: bool,
    ) -> Self {
        Self {
            shape,
            ask,
            select,
            node,
            asked,
        }
    }

    /// The shape that declares the target, as the engine renders a term.
    #[must_use]
    pub fn shape(&self) -> &str {
        &self.shape
    }

    /// The target's `sh:ask` query text — with the PREFIX header the target's
    /// `sh:prefixes` supply — which identifies the target among the shape's `sh:target`s.
    #[must_use]
    pub fn ask(&self) -> &str {
        &self.ask
    }

    /// The target's `sh:select` query text, with the same PREFIX header.
    #[must_use]
    pub fn select(&self) -> &str {
        &self.select
    }

    /// The node the two queries disagree about, as the engine renders a term.
    #[must_use]
    pub fn node(&self) -> &str {
        &self.node
    }

    /// The ASK's answer with `$this` pre-bound to [`Self::node`]; the SELECT's is the
    /// opposite.
    #[must_use]
    pub const fn asked(&self) -> bool {
        self.asked
    }
}

impl fmt::Display for SparqlTargetDisagreement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sparql-target-disagreement: a sh:SPARQLTarget of shape {shape} answers two ways \
             for {node}: its sh:ask, with $this pre-bound to that node, is {asked}, and its \
             sh:select {selects} return it. SHACL Advanced Features section 3.1 defines the \
             target by the SELECT and lets the ASK decide a given node (\"If the ASK query \
             evaluates to true then the node is in the target of the shape\"), so the two \
             state one target and must agree; with them disagreeing, checking the node would \
             not give the verdict a whole-graph validation gives it. Make the sh:ask true \
             exactly for the nodes the sh:select returns.\n  sh:ask: {ask}\n  sh:select: \
             {select}",
            shape = self.shape,
            node = self.node,
            asked = self.asked,
            selects = if self.asked { "does not" } else { "does" },
            ask = self.ask.replace('\n', " "),
            select = self.select.replace('\n', " "),
        )
    }
}

impl std::error::Error for SparqlTargetDisagreement {}

/// A syntax-rule violation as a declaration's parser reports it, before the declaration
/// is named: the id of the rule, when a numbered rule states it, and the diagnostic.
pub(crate) type RuleViolation = (Option<&'static str>, String);

/// Preserve parser failures until the caller attaches the declaration name.
/// Restore reports a single declaration. Graph loading collects all of them.
pub(crate) struct DeclarationFailure {
    detail: RuleViolation,
    syntax: Result<Option<DeclarationSyntax>, purrdf_lex::allocation::StorageError>,
}

impl From<RuleViolation> for DeclarationFailure {
    fn from(detail: RuleViolation) -> Self {
        Self {
            detail,
            syntax: Ok(None),
        }
    }
}

impl DeclarationFailure {
    pub(crate) fn annotation(
        cause: Result<
            Box<crate::result_annotations::AnnotationError>,
            purrdf_lex::allocation::StorageError,
        >,
    ) -> Self {
        let detail = match &cause {
            Ok(error) => (error.rule(), error.to_string()),
            Err(_) => (None, String::new()),
        };
        Self {
            detail,
            syntax: cause.map(DeclarationSyntax::Annotation).map(Some),
        }
    }
    pub(crate) fn syntax(
        rule: Option<&'static str>,
        message: impl FnOnce(&purrdf_sparql_algebra::ParseError) -> String,
        query: String,
        cause: purrdf_sparql_algebra::ParseError,
        site: impl FnOnce() -> Result<crate::sparql::QuerySite, purrdf_lex::allocation::StorageError>,
    ) -> Self {
        let syntax = crate::sparql::SyntaxError::capture(query, cause, site);
        let message = match &syntax {
            Ok(error) => message(error.input().1),
            Err(_) => String::new(),
        };
        Self {
            detail: (rule, message),
            syntax: syntax.map(DeclarationSyntax::Query).map(Some),
        }
    }

    pub(crate) fn named(
        self,
        declaration: impl FnOnce() -> String,
    ) -> Result<IllFormedDeclaration, purrdf_lex::allocation::StorageError> {
        let syntax = self.syntax?;
        let (rule, message) = self.detail;
        Ok(IllFormedDeclaration {
            declaration: declaration(),
            rule,
            message,
            syntax,
        })
    }

    pub(crate) fn restore(
        self,
        parser: &crate::shapes::Parser<'_>,
        declaration: impl FnOnce() -> String,
    ) -> String {
        match self.syntax {
            Err(cause) => parser.retain_native_refusal(ShapesError::Storage(cause)),
            Ok(Some(DeclarationSyntax::Query(error))) => {
                parser.retain_native_refusal(ShapesError::SparqlSyntax(error))
            }
            Ok(Some(DeclarationSyntax::Annotation(error))) => {
                parser.retain_native_refusal(ShapesError::ResultAnnotation(error))
            }
            Ok(None) => {
                let (rule, message) = self.detail;
                IllFormedDeclaration::new(declaration(), rule, message).to_string()
            }
        }
    }
}

/// Original query or annotation input disambiguates identical presentation.
#[derive(Debug, Clone)]
enum DeclarationSyntax {
    Query(Box<crate::sparql::SyntaxError>),
    Annotation(Box<crate::result_annotations::AnnotationError>),
}

impl DeclarationSyntax {
    fn key(
        &self,
    ) -> (
        Option<&str>,
        Option<&crate::result_annotations::AnnotationError>,
    ) {
        match self {
            Self::Query(result) => (Some(result.input().0), None),
            Self::Annotation(result) => (None, Some(result.as_ref())),
        }
    }

    fn cause(&self) -> &dyn thin_rust_error::StructuredError {
        match self {
            Self::Query(result) => result.as_ref(),
            Self::Annotation(result) => result.as_ref(),
        }
    }
}
impl PartialEq for DeclarationSyntax {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for DeclarationSyntax {}
impl std::hash::Hash for DeclarationSyntax {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.key(), state);
    }
}
impl PartialOrd for DeclarationSyntax {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DeclarationSyntax {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

/// One violation of a syntax rule by one SHACL-SPARQL or SHACL-AF declaration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IllFormedDeclaration {
    declaration: String,
    rule: Option<&'static str>,
    message: String,
    syntax: Option<DeclarationSyntax>,
}

impl IllFormedDeclaration {
    pub(crate) fn new(
        declaration: impl Into<String>,
        rule: Option<&'static str>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            declaration: declaration.into(),
            rule,
            message: message.into(),
            syntax: None,
        }
    }

    /// The query, including its prefix header, and its native parse failure.
    #[must_use]
    pub fn query_failure(&self) -> Option<(&str, &purrdf_sparql_algebra::ParseError)> {
        let DeclarationSyntax::Query(result) = self.syntax.as_ref()? else {
            return None;
        };
        Some(result.input())
    }

    /// The declaration, as the engine renders it: e.g. `validator _:b0 of the
    /// constraint component <http://example.org/ns#C>, via
    /// <http://www.w3.org/ns/shacl#nodeValidator>`, or `the sh:SPARQLFunction
    /// <http://example.org/ns#f>`.
    #[must_use]
    pub fn declaration(&self) -> &str {
        &self.declaration
    }

    /// The id of the syntax rule the declaration violates, as the specification's
    /// "Summary of Syntax Rules" spells it — e.g. `nodeValidator-class` (SHACL 1.2
    /// SPARQL Extensions), `parameter-name-not-in`, `SPARQLFunction-query` (SHACL
    /// Advanced Features). `None` for a refusal no numbered rule states: a term the
    /// engine would otherwise silently ignore, or a declaration that would be
    /// evaluated ambiguously.
    #[must_use]
    pub const fn rule(&self) -> Option<&'static str> {
        self.rule
    }

    /// The engine's diagnostic for this one violation.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for IllFormedDeclaration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.declaration, self.message)?;
        if let Some(rule) = self.rule {
            write!(f, " [syntax rule {rule}]")?;
        }
        Ok(())
    }
}

/// A shapes graph refused because SHACL-SPARQL or SHACL-AF declarations in it — or the
/// `sh:message` values of a node (SHACL 1.2 Core `message-datatype`) — violate syntax
/// rules, with every violation the graph contains, in a deterministic order.
///
/// SHACL 1.2 Core, "Handling of Ill-formed Shapes Graphs": "If the shapes graph contains
/// ill-formed nodes, then the result of the validation process is undefined. A SHACL
/// processor SHOULD produce a failure in this case." PurRDF treats that SHOULD as a MUST,
/// and the sentence has no reachability qualifier: a declaration no shape reaches is
/// refused exactly like one a shape uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IllFormedShapesGraph {
    violations: Vec<IllFormedDeclaration>,
}

impl IllFormedShapesGraph {
    /// `violations`, sorted and de-duplicated; `None` when there are none.
    pub(crate) fn from_violations(mut violations: Vec<IllFormedDeclaration>) -> Option<Self> {
        violations.sort();
        violations.dedup();
        (!violations.is_empty()).then_some(Self { violations })
    }

    /// Every violation, sorted by declaration, rule and message.
    #[must_use]
    pub fn violations(&self) -> &[IllFormedDeclaration] {
        &self.violations
    }
}

impl fmt::Display for IllFormedShapesGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the shapes graph is ill-formed: {} declaration{} violate{} a syntax rule, and SHACL \
             1.2 Core says \"A SHACL processor SHOULD produce a failure in this case\"",
            self.violations.len(),
            if self.violations.len() == 1 { "" } else { "s" },
            if self.violations.len() == 1 { "s" } else { "" },
        )?;
        for violation in &self.violations {
            write!(f, "\n  {violation}")?;
        }
        Ok(())
    }
}

impl std::error::Error for IllFormedShapesGraph {}

/// A query executed with pre-bound variables that violates a pre-binding restriction of
/// SHACL 1.2 SPARQL Extensions, Appendix A — a `MINUS`, a `VALUES`, an `AS ?var` for a
/// potentially pre-bound variable, among the restrictions PurRDF enforces.
///
/// As [`ShapesError::Prebinding`], the refusal of a query the engine executes: the
/// selected validator of a custom constraint component a shape uses, or a
/// `sh:SPARQLFunction` a node expression or reachable SPARQL text calls. The same value
/// describes a violating query nothing executes in the `unexecuted` section of
/// [`crate::lint`], where it is a finding rather than a refusal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrebindingViolation {
    declaration: String,
    message: String,
    cause: PrebindingCause,
    rule: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PrebindingCause {
    Legacy(crate::prebinding::Violation),
    Dated(crate::profile::AdmissionRefusal),
}

impl PrebindingCause {
    fn original(&self) -> &(dyn thin_rust_error::NativeError + 'static) {
        match self {
            Self::Legacy(cause) => cause,
            Self::Dated(cause) => cause,
        }
    }
}

impl PrebindingViolation {
    pub(crate) fn new(
        declaration: impl Into<String>,
        refusal: crate::shapes::QueryRefusal,
    ) -> Self {
        use crate::shapes::QueryRefusal;
        let (message, cause) = match refusal {
            QueryRefusal::Legacy { message, cause } => (message, PrebindingCause::Legacy(cause)),
            QueryRefusal::Dated(cause) => (cause.to_string(), PrebindingCause::Dated(cause)),
        };
        Self {
            declaration: declaration.into(),
            message,
            cause,
            rule: false,
        }
    }

    pub(crate) const fn for_rule(mut self) -> Self {
        self.rule = true;
        self
    }

    /// The declaration whose query violates the restriction, as the engine renders it.
    #[must_use]
    pub fn declaration(&self) -> &str {
        &self.declaration
    }

    /// The restriction violated, naming the offending construct.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PrebindingViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.rule {
            return write!(f, "{}: {}", self.declaration, self.message);
        }
        write!(
            f,
            "{}: its query violates a pre-binding restriction [syntax rule \
             pre-binding-limitations]: {}",
            self.declaration, self.message
        )
    }
}

impl std::error::Error for PrebindingViolation {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.original())
    }
}

impl From<ShapesImportError> for ShapesError {
    fn from(error: ShapesImportError) -> Self {
        Self::Imports(error)
    }
}

impl From<String> for ShapesError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

impl From<&str> for ShapesError {
    fn from(message: &str) -> Self {
        Self::Invalid(message.to_owned())
    }
}

thin_rust_error::variant_from!(ShapesError { Conformance(crate::report::ConformanceError) });

thin_rust_error::variant_from!(ShapesError { Text(crate::text_ingest::TextErrors) });

impl From<crate::free_expression::ExprSelectorError> for ShapesError {
    fn from(error: crate::free_expression::ExprSelectorError) -> Self {
        match error {
            crate::free_expression::ExprSelectorError::Storage(cause) => Self::Storage(cause),
            error => Self::Selector(Box::new(error)),
        }
    }
}

impl thin_rust_error::StructuredError for ShaclJsRefusal {
    thin_rust_error::error_visit! {
        @record self { node, term, message } => "shacl-js-refusal" {
            "node" => Text(&self.node), "term" => Text(&self.term), "message" => Text(&self.message),
        }
    }
}

impl thin_rust_error::StructuredError for UnsupportedTargetRefusal {
    thin_rust_error::error_visit! {
        @record self { shape, target, message } => "shacl-unsupported-target" {
            "shape" => Text(&self.shape), "target" => Text(&self.target), "message" => Text(&self.message),
        }
    }
}

impl thin_rust_error::StructuredError for SparqlTargetDisagreement {
    thin_rust_error::error_visit! {
        @record self { shape, ask, select, node, asked } => "shacl-sparql-target-disagreement" {
            "shape" => Text(&self.shape), "ask" => Text(&self.ask), "select" => Text(&self.select),
            "node" => Text(&self.node), "asked" => Boolean(self.asked),
        }
    }
}

impl thin_rust_error::StructuredError for IllFormedDeclaration {
    thin_rust_error::error_visit! {
        @record self { declaration, rule, message, syntax } => "shacl-ill-formed-declaration" {
            "syntax" => Value(self.syntax.as_ref().map(DeclarationSyntax::cause).map_or(thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Cause)),
            "declaration" => Text(&self.declaration),
            "rule" => Value(self.rule.map_or(thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Code)),
            "message" => Text(&self.message),
        }
    }
}

impl thin_rust_error::StructuredError for IllFormedShapesGraph {
    thin_rust_error::error_visit! {
        @record self { violations } => "shacl-ill-formed-shapes-graph" {
            "violations" => List(self.violations.iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
        }
    }
}

impl thin_rust_error::StructuredError for PrebindingViolation {
    thin_rust_error::error_visit! {
        @record self { declaration, message, cause, rule } => "shacl-prebinding-violation" {
            "declaration" => Text(&self.declaration), "message" => Text(&self.message),
            "cause" => Cause(self.cause.original()), "rule" => Boolean(self.rule),
        }
    }
}

thin_rust_error::variant_from!(ShapesError { Binding(crate::engine::BindingRefusal) });

impl From<crate::expression::SparqlCallError> for ShapesError {
    fn from(error: crate::expression::SparqlCallError) -> Self {
        Self::SparqlCall(Box::new(error))
    }
}

thin_rust_error::variant_from!(ShapesError { ViewAdmission(crate::data_view::ViewAdmissionError) });

thin_rust_error::variant_from!(ShapesError { ProfileRequest(crate::profile::ProfileRequestError) });

thin_rust_error::variant_from!(ShapesError { RuleAdmission(crate::rules::RuleAdmissionError) });

thin_rust_error::variant_from!(ShapesError { RuleWellFormedness(crate::srl::ir::WellFormednessError) });
