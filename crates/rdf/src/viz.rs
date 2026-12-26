// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Statement-centric RDF 1.2 visualization projection.
//!
//! The core contract is the [`VizProjection`]: a renderer-neutral Statement
//! Incidence Model that keeps structural statements separate from assertions,
//! reifiers, annotations, graph context, and dialect diagnostics. Renderers use
//! this model; they do not rediscover RDF 1.2 statement structure from flat quads.
//!
//! [`VizPresentation`] adds caller-owned labels, roles, navigation, compound
//! boundaries and explicitly ordered scenarios over those identities. Use
//! [`build_presented_export`] and [`render_presented_export_svg`] for the complete
//! native result; the enriched export owns its normalized instructions, geometry
//! and full element index. Its nested native export describes the visible RDF
//! detail panel and retains its own native-only index. A scenario declares a view
//! of interactions, never an observed runtime execution or inferred dependency order.
//!
//! Presentation admission accepts at most 2048 instructions and memberships,
//! 262144 UTF-8 text bytes, 4096 bytes per display label and 64 containment levels.
//! Navigation accepts at most 8192 bytes. Enriched layout admits at most 2048
//! native scene elements, distances up to 4096, 64 crossing sweeps and a complete
//! canvas (including the legend) no larger than 16384 units per axis. Exceeding
//! these bounds refuses the view; labels and RDF facts are never silently dropped.
//! The native compact, incidence and table factories remain available independently.

use purrdf_core::TermBox;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};

use purrdf_iri::PrefixMap;
use purrdf_lex::json::record::ToJson;
use purrdf_lex::literal_escape::{self, Carrier};
use purrdf_lex::term_syntax;

use crate::{QuadIds, RdfDataset, RdfTextDirection, TermRef, TermValue};

mod error;
mod json;
mod layout;
mod layout_error;
mod predicate_error;
mod presentation;
mod scene;
mod scene_error;
mod spec_error;
mod svg;

pub use error::{VizError, VizFocusAmbiguity, VizIdentityCollision};
pub use layout::*;
pub use layout_error::{VizLayoutArithmetic, VizLayoutError};
pub use predicate_error::{VizPredicateError, VizResolvedPredicate};
pub use presentation::*;
pub use scene::*;
pub use scene_error::VizSceneError;
pub use spec_error::{VizSpecError, VizVocabularyError};
pub use svg::*;

const DEFAULT_GRAPH_ID: &str = "graph:default";
const DEFAULT_MAX_STATEMENTS: usize = 500;
/// Visualization schema version embedded in structured exports.
pub const VIZ_EXPORT_SCHEMA_VERSION: &str = "purrdf-viz-export-1";

/// A typed term identifier within one deterministic visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizTermId(pub String);

/// A typed structural-statement identifier within one visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizStatementId(pub String);

/// A typed assertion identifier within one visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizAssertionId(pub String);

/// A typed relation identifier within one visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizRelationId(pub String);

/// A typed reference identifier within one visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizReferenceId(pub String);

/// A typed named-graph identifier within one visualization projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VizGraphId(pub String);

/// A reference to either an ordinary RDF term or a structural statement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizValueRef {
    /// A non-triple RDF term.
    Term {
        /// The referenced term id.
        id: VizTermId,
    },
    /// An RDF 1.2 triple term represented by its structural statement id.
    Statement {
        /// The referenced structural statement id.
        id: VizStatementId,
    },
}

/// A JSON-friendly RDF term value used by visualization exports.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizTermValue {
    /// An IRI term.
    Iri {
        /// The full IRI string.
        value: String,
    },
    /// A blank node term.
    Blank {
        /// The blank-node label.
        label: String,
        /// The blank-node scope ordinal.
        scope: u32,
    },
    /// A literal term, including RDF 1.2 base direction.
    Literal {
        /// The literal lexical form.
        lexical_form: String,
        /// The expanded datatype IRI.
        datatype: String,
        /// The language tag, when present.
        language: Option<String>,
        /// The RDF 1.2 base direction, when present.
        direction: Option<VizTextDirection>,
    },
}

/// RDF 1.2 base direction in exported visualization metadata: the workspace's one
/// direction type, written `ltr`/`rtl` in the visualization JSON.
pub type VizTextDirection = RdfTextDirection;

/// Visualization role attached to a term or statement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizRole {
    /// The current focus selected by the caller.
    Focus,
    /// A term used as a reifier.
    Reifier,
    /// A term used as a graph name.
    GraphName,
    /// A term used as a predicate.
    Predicate,
    /// A statement represented by a quoted triple term.
    QuotedStatement,
    /// A statement represented by an assertion.
    AssertedStatement,
    /// A statement with explicit annotations.
    AnnotatedStatement,
    /// A caller-supplied role.
    Custom(String),
}

/// RDF dialect/conformance state surfaced by the visualization projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizDialect {
    /// Standard RDF 1.2 position.
    Rdf12,
    /// Symmetric RDF 1.2 position, such as a triple term in subject position.
    SymmetricRdf12,
    /// Generalized RDF position.
    GeneralizedRdf,
}

/// A typed visualization diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VizDiagnostic {
    /// Deterministic diagnostic id.
    pub id: String,
    /// Stable machine-readable diagnostic code.
    pub code: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional projection id the diagnostic refers to.
    pub target: Option<String>,
    /// Dialect classification for the diagnostic.
    pub dialect: VizDialect,
}

/// A caller-supplied role rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VizRoleRule {
    /// Predicate IRI that activates this role.
    pub predicate_iri: String,
    /// Role to attach when the predicate is present.
    pub role: VizRole,
}

/// A caller-supplied vocabulary mapping used by specs and labels.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VizVocabularyMapping {
    /// Compact prefix.
    pub prefix: String,
    /// IRI namespace.
    pub namespace: String,
}

/// Graph-context filtering policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum VizGraphPolicy {
    /// Include every graph context.
    #[default]
    All,
    /// Include only graph selectors listed here. A selector is `default`, a
    /// full graph-name IRI, a compact blank-node label, a canonical term key,
    /// or a deterministic visualization graph id.
    Include(Vec<String>),
}

/// Label generation policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VizLabelPolicy {
    /// Generate compact labels from term values.
    #[default]
    Compact,
    /// Use full RDF term strings.
    Full,
}

/// Visualization mode requested by a spec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VizMode {
    /// Compact resource graph.
    #[default]
    Compact,
    /// Exact statement/incidence graph.
    Incidence,
    /// Statement table/matrix rows.
    Table,
}

/// Column available in the statement table projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizTableField {
    /// Structural statement text and identity.
    Statement,
    /// Graphs containing assertion occurrences.
    AssertedIn,
    /// Reifier count.
    Reifiers,
    /// Annotation count across the statement's reifiers.
    Annotations,
    /// Incoming triple-term reference count.
    ReferencedBy,
    /// Structural triple-term nesting depth.
    Depth,
    /// Dialect and conformance diagnostics.
    Diagnostics,
}

impl VizTableField {
    /// The column heading rendered for the field.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Statement => "Statement",
            Self::AssertedIn => "Asserted in",
            Self::Reifiers => "Reifiers",
            Self::Annotations => "Annotations",
            Self::ReferencedBy => "Referenced by",
            Self::Depth => "Depth",
            Self::Diagnostics => "Diagnostics",
        }
    }
}

/// Caller-provided semantic lens for visualization projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizSpec {
    /// Requested visualization mode.
    pub mode: VizMode,
    /// Optional focus term or statement key.
    pub focus: Option<String>,
    /// Role rules keyed by caller vocabulary.
    pub role_rules: Vec<VizRoleRule>,
    /// Caller-provided vocabulary mappings.
    pub vocabulary: Vec<VizVocabularyMapping>,
    /// Graph filtering policy.
    pub graph_policy: VizGraphPolicy,
    /// Label policy.
    pub label_policy: VizLabelPolicy,
    /// Maximum structural statements accepted by this spec.
    pub max_statements: usize,
    /// Maximum visible terms accepted by this spec.
    pub max_terms: usize,
    /// Statement table fields requested by the caller.
    pub table_fields: Vec<VizTableField>,
}

impl Default for VizSpec {
    fn default() -> Self {
        Self {
            mode: VizMode::Compact,
            focus: None,
            role_rules: Vec::new(),
            vocabulary: Vec::new(),
            graph_policy: VizGraphPolicy::All,
            label_policy: VizLabelPolicy::Compact,
            max_statements: DEFAULT_MAX_STATEMENTS,
            max_terms: DEFAULT_MAX_STATEMENTS * 3,
            table_fields: vec![
                VizTableField::Statement,
                VizTableField::AssertedIn,
                VizTableField::Reifiers,
                VizTableField::Annotations,
                VizTableField::ReferencedBy,
                VizTableField::Depth,
                VizTableField::Diagnostics,
            ],
        }
    }
}

/// A graph-like input quad for callers that do not already have an [`RdfDataset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizInputQuad {
    /// Subject value.
    pub subject: TermValue,
    /// Predicate IRI.
    pub predicate: String,
    /// Object value.
    pub object: TermValue,
    /// Optional graph name.
    pub graph_name: Option<TermValue>,
}

/// A graph-like reification relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizInputReifier {
    /// Reifier value.
    pub reifier: TermValue,
    /// Reified structural statement.
    pub statement: VizInputStatement,
    /// Optional graph name for the reification relation.
    pub graph_name: Option<TermValue>,
}

/// A graph-like annotation relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizInputAnnotation {
    /// Reifier value.
    pub reifier: TermValue,
    /// Annotation predicate IRI.
    pub predicate: String,
    /// Annotation object.
    pub object: TermValue,
    /// Optional graph name for the annotation relation.
    pub graph_name: Option<TermValue>,
}

/// A graph-like structural statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizInputStatement {
    /// Subject value.
    pub subject: TermValue,
    /// Predicate IRI.
    pub predicate: String,
    /// Object value.
    pub object: TermValue,
}

/// Graph-like visualization input for callers that do not hold an [`RdfDataset`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VizGraphInput {
    /// Asserted quads. Properties of an explicitly declared reifier are rendered
    /// as annotation relations, retaining the quad's own graph context.
    pub quads: Vec<VizInputQuad>,
    /// Reification relations.
    pub reifiers: Vec<VizInputReifier>,
    /// Annotation relations.
    pub annotations: Vec<VizInputAnnotation>,
}

/// A projected ordinary RDF term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizTerm {
    /// Deterministic term id.
    pub id: VizTermId,
    /// Term value.
    pub value: VizTermValue,
    /// Display label.
    pub label: String,
    /// Roles this term plays in the projection.
    pub roles: Vec<VizRole>,
}

/// A projected RDF 1.2 structural statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizStatement {
    /// Deterministic statement id.
    pub id: VizStatementId,
    /// Statement subject.
    pub subject: VizValueRef,
    /// Statement predicate.
    pub predicate: VizTermId,
    /// Statement object.
    pub object: VizValueRef,
    /// Graphs where this statement is asserted.
    pub asserted_in: Vec<VizGraphId>,
    /// Structural nesting depth.
    pub nesting_depth: u32,
    /// Number of places where this statement is referenced as a triple term.
    pub incoming_references: u32,
    /// Dialect/conformance classification for this statement.
    pub dialect: VizDialect,
    /// Roles this statement plays in the projection.
    pub roles: Vec<VizRole>,
}

/// A concrete assertion occurrence for a structural statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizAssertion {
    /// Deterministic assertion id.
    pub id: VizAssertionId,
    /// Asserted statement id.
    pub statement: VizStatementId,
    /// Assertion graph.
    pub graph: VizGraphId,
}

/// A projected relation in the RDF 1.2 statement layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VizRelation {
    /// A reifier term reifies a structural statement.
    Reifies {
        /// Deterministic relation id.
        id: VizRelationId,
        /// Reifier term.
        reifier: VizTermId,
        /// Reified statement.
        statement: VizStatementId,
        /// Relation graph context.
        graph: VizGraphId,
    },
    /// An annotation is an ordinary predicate/object relation from a reifier.
    Annotation {
        /// Deterministic relation id.
        id: VizRelationId,
        /// Annotated reifier term.
        reifier: VizTermId,
        /// Annotation predicate term.
        predicate: VizTermId,
        /// Annotation object.
        object: VizValueRef,
        /// Relation graph context.
        graph: VizGraphId,
    },
}

/// A reference to a structural statement as a triple term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizReference {
    /// Deterministic reference id.
    pub id: VizReferenceId,
    /// Referenced structural statement.
    pub statement: VizStatementId,
    /// Exact place where the triple term occurs.
    pub site: VizReferenceSite,
}

/// Subject or object position occupied by a triple term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizPosition {
    /// Subject position.
    Subject,
    /// Object position.
    Object,
}

/// Exact source site for a structural-statement reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum VizReferenceSite {
    /// Triple term occurs in another structural statement.
    Statement {
        /// Containing structural statement.
        statement: VizStatementId,
        /// Subject or object position.
        position: VizPosition,
    },
    /// Triple term is the target of a reification relation.
    Reification {
        /// Containing reification relation.
        relation: VizRelationId,
    },
    /// Triple term occurs as an annotation object.
    Annotation {
        /// Containing annotation relation.
        relation: VizRelationId,
    },
    /// Triple term occurs as a graph name in generalized RDF.
    GraphName {
        /// Containing graph record.
        graph: VizGraphId,
    },
}

/// A graph context known to the visualization projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizGraph {
    /// Deterministic graph id.
    pub id: VizGraphId,
    /// Graph term. `None` is the default graph.
    pub term: Option<VizValueRef>,
    /// Display label.
    pub label: String,
}

/// A statement table row derived from the projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizTableRow {
    /// Statement id.
    pub statement: VizStatementId,
    /// Assertion graph ids.
    pub asserted_in: Vec<VizGraphId>,
    /// Reifier count.
    pub reifier_count: usize,
    /// Annotation count attached to all statement reifiers.
    pub annotation_count: usize,
    /// Reference count.
    pub referenced_by: u32,
    /// Nesting depth.
    pub depth: u32,
}

/// Statement table projection with caller-selected columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizTable {
    /// Columns in display order.
    pub fields: Vec<VizTableField>,
    /// Structural statement rows.
    pub rows: Vec<VizTableRow>,
}

/// The renderer-neutral Statement Incidence Model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizProjection {
    /// Terms in deterministic order.
    pub terms: Vec<VizTerm>,
    /// Structural statements in deterministic order.
    pub statements: Vec<VizStatement>,
    /// Assertions in deterministic order.
    pub assertions: Vec<VizAssertion>,
    /// Reification and annotation relations in deterministic order.
    pub relations: Vec<VizRelation>,
    /// Graph contexts in deterministic order.
    pub graphs: Vec<VizGraph>,
    /// Triple-term references in deterministic order.
    pub references: Vec<VizReference>,
    /// Statement table rows in deterministic order.
    pub table: VizTable,
    /// Diagnostics in deterministic order.
    pub diagnostics: Vec<VizDiagnostic>,
}

/// Backwards-friendly alias for the renderer-neutral visualization model.
pub type VizModel = VizProjection;

/// A versioned visualization export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizExport {
    /// Export schema version.
    pub schema_version: String,
    /// Normalized semantic view specification.
    pub spec: VizSpec,
    /// Deterministic spec hash.
    pub spec_hash: String,
    /// Deterministic projected-model hash.
    pub model_hash: String,
    /// Deterministic semantic-scene hash.
    pub scene_hash: String,
    /// Projected model.
    pub model: VizProjection,
    /// Renderer-neutral semantic scene.
    pub scene: VizScene,
    /// Complete deterministic geometry.
    pub layout: VizLayout,
    /// SVG element to model-id index.
    pub element_index: Vec<VizElementIndexEntry>,
    /// Export diagnostics.
    pub diagnostics: Vec<VizDiagnostic>,
}

/// SVG element to projection-id mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VizElementIndexEntry {
    /// SVG element id.
    pub element_id: String,
    /// Scene element id.
    pub scene_id: String,
    /// Semantic identities represented by the element.
    pub bindings: Vec<VizSemanticRef>,
    /// Typed element kind.
    pub kind: VizElementKind,
}

/// SVG element grammar used by the load-bearing element index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VizElementKind {
    /// Node group.
    NodeGroup,
    /// Node shape.
    NodeShape,
    /// Node text label.
    NodeLabel,
    /// Node badge.
    NodeBadge,
    /// Node badge label.
    NodeBadgeLabel,
    /// Node port.
    NodePort,
    /// Edge group.
    EdgeGroup,
    /// Edge route path.
    EdgePath,
    /// Edge text label.
    EdgeLabel,
    /// Edge badge.
    EdgeBadge,
    /// Edge badge label.
    EdgeBadgeLabel,
    /// Addressable statement anchor.
    EdgeAnchor,
    /// Statement-anchor label.
    EdgeAnchorLabel,
    /// Statement-anchor badge.
    EdgeAnchorBadge,
    /// Statement-anchor badge label.
    EdgeAnchorBadgeLabel,
    /// Statement table.
    Table,
    /// Statement table cell.
    TableCell,
    /// Statement table cell label.
    TableLabel,
    /// Visual grammar legend.
    Legend,
    /// Visual grammar legend entry.
    LegendEntry,
    /// Visual grammar legend label.
    LegendLabel,
    /// Geometric component or scenario region frame.
    PresentationFrame,
    /// Component or scenario frame label.
    PresentationFrameLabel,
    /// Explicit component boundary crossing.
    BoundaryPort,
    /// Declared participant lifeline.
    Lifeline,
    /// Validated caller-supplied SVG navigation link.
    Navigation,
    /// Visible heading identifying the complete RDF detail panel.
    DetailHeading,
}

/// Project a dataset into the renderer-neutral Statement Incidence Model.
///
/// A reifier's properties are visual annotation relations even when their graph
/// differs from the reifier declaration's graph. This role projection preserves
/// each quad's graph and does not change the carrier's graph-scoped RDF tables.
/// Graph filtering selects occurrences; it does not erase known reifier identity.
pub fn project_dataset(dataset: &RdfDataset, spec: &VizSpec) -> Result<VizProjection, VizError> {
    let mut builder = ProjectionBuilder::new(spec);
    builder.add_default_graph();
    for quad in dataset.quads() {
        builder.add_dataset_quad(dataset, quad)?;
    }
    for (reifier, triple, graph) in dataset.reifiers_with_graph() {
        builder.add_reifier(
            dataset.term_value(reifier),
            dataset.term_value(triple),
            graph.map(|g| dataset.term_value(g)),
        )?;
    }
    for (reifier, predicate, object, graph) in dataset.annotations_with_graph() {
        let predicate_iri = annotation_predicate_iri(dataset, predicate)?;
        builder.add_annotation(
            dataset.term_value(reifier),
            &predicate_iri,
            dataset.term_value(object),
            graph.map(|g| dataset.term_value(g)),
        )?;
    }
    builder.finish()
}

/// Project graph-like caller input into the renderer-neutral Statement Incidence Model.
pub fn project_graph_input(
    input: &VizGraphInput,
    spec: &VizSpec,
) -> Result<VizProjection, VizError> {
    let mut builder = ProjectionBuilder::new(spec);
    builder.add_default_graph();
    let reifiers: BTreeSet<_> = input.reifiers.iter().map(|row| &row.reifier).collect();
    for quad in &input.quads {
        builder.add_quad(
            quad.subject.clone(),
            quad.predicate.clone(),
            quad.object.clone(),
            quad.graph_name.clone(),
            reifiers.contains(&quad.subject),
        )?;
    }
    for reifier in &input.reifiers {
        builder.add_reifier(
            reifier.reifier.clone(),
            TermValue::Triple {
                s: TermBox::new(reifier.statement.subject.clone()),
                p: TermBox::new(TermValue::Iri(reifier.statement.predicate.clone())),
                o: TermBox::new(reifier.statement.object.clone()),
            },
            reifier.graph_name.clone(),
        )?;
    }
    for annotation in &input.annotations {
        builder.add_annotation(
            annotation.reifier.clone(),
            &annotation.predicate,
            annotation.object.clone(),
            annotation.graph_name.clone(),
        )?;
    }
    builder.finish()
}

/// Project a dataset and serialize the model to deterministic JSON.
pub fn project_dataset_json(dataset: &RdfDataset, spec: &VizSpec) -> Result<String, VizError> {
    let projection = project_dataset(dataset, spec)?;
    compact_json(&projection)
}

fn compact_json(value: &impl ToJson) -> Result<String, VizError> {
    purrdf_lex::json::record::record_string(value).map_err(VizError::Storage)
}

#[derive(Debug, Clone)]
struct TermDraft {
    value: VizTermValue,
    label: String,
    roles: BTreeSet<VizRole>,
}

#[derive(Debug, Clone)]
struct StatementDraft {
    subject: VizValueRef,
    predicate: VizTermId,
    object: VizValueRef,
    asserted_in: BTreeSet<VizGraphId>,
    nesting_depth: u32,
    dialect: VizDialect,
    roles: BTreeSet<VizRole>,
}

#[derive(Debug, Clone)]
struct AssertionDraft {
    statement: VizStatementId,
    graph: VizGraphId,
}

#[derive(Debug, Clone)]
struct GraphDraft {
    term: Option<VizValueRef>,
    label: String,
}

#[derive(Debug)]
struct ProjectionBuilder<'a> {
    spec: &'a VizSpec,
    /// The spec's vocabulary as a prefix map, for label compaction.
    prefixes: PrefixMap,
    terms: BTreeMap<VizTermId, TermDraft>,
    term_by_key: BTreeMap<String, VizTermId>,
    statements: BTreeMap<VizStatementId, StatementDraft>,
    statement_by_key: BTreeMap<String, VizStatementId>,
    assertions: BTreeMap<VizAssertionId, AssertionDraft>,
    relations: BTreeMap<VizRelationId, VizRelation>,
    graphs: BTreeMap<VizGraphId, GraphDraft>,
    graph_by_key: BTreeMap<String, VizGraphId>,
    references: BTreeMap<VizReferenceId, VizReference>,
    diagnostics: BTreeMap<String, VizDiagnostic>,
    role_predicates_seen: BTreeSet<String>,
    identity_keys: BTreeMap<String, String>,
}

impl<'a> ProjectionBuilder<'a> {
    fn new(spec: &'a VizSpec) -> Self {
        Self {
            spec,
            prefixes: spec
                .vocabulary
                .iter()
                .map(|mapping| (mapping.prefix.as_str(), mapping.namespace.as_str()))
                .collect(),
            terms: BTreeMap::new(),
            term_by_key: BTreeMap::new(),
            statements: BTreeMap::new(),
            statement_by_key: BTreeMap::new(),
            assertions: BTreeMap::new(),
            relations: BTreeMap::new(),
            graphs: BTreeMap::new(),
            graph_by_key: BTreeMap::new(),
            references: BTreeMap::new(),
            diagnostics: BTreeMap::new(),
            role_predicates_seen: BTreeSet::new(),
            identity_keys: BTreeMap::new(),
        }
    }

    fn add_dataset_quad(&mut self, dataset: &RdfDataset, quad: QuadIds) -> Result<(), VizError> {
        let subject = dataset.term_value(quad.s);
        let predicate = match dataset.resolve(quad.p) {
            TermRef::Iri(iri) => iri.to_owned(),
            _ => {
                return Err(VizError::InvalidPredicate(VizPredicateError::DatasetQuad {
                    predicate_id: quad.p,
                    actual: VizResolvedPredicate::capture(dataset, quad.p),
                }));
            }
        };
        let object = dataset.term_value(quad.o);
        let graph = quad.g.map(|g| dataset.term_value(g));
        self.add_quad(
            subject,
            predicate,
            object,
            graph,
            dataset.reifier_quads_of(quad.s).next().is_some(),
        )
    }

    fn add_quad(
        &mut self,
        subject: TermValue,
        predicate: String,
        object: TermValue,
        graph_name: Option<TermValue>,
        subject_is_reifier: bool,
    ) -> Result<(), VizError> {
        if !self.graph_selected(graph_name.as_ref()) {
            return Ok(());
        }
        if subject_is_reifier {
            return self.add_annotation(subject, &predicate, object, graph_name);
        }
        let graph = self.graph_id(graph_name)?;
        let statement = self.statement_id(subject, predicate, object)?;
        self.apply_role_rules_to_value(&statement);
        let assertion_key = format!("{}|{}", statement.0, graph.0);
        let assertion = VizAssertionId(self.mint_id("assertion", &assertion_key)?);
        self.assertions.insert(
            assertion,
            AssertionDraft {
                statement: statement.clone(),
                graph: graph.clone(),
            },
        );
        let draft = self
            .statements
            .get_mut(&statement)
            .expect("statement inserted before assertion");
        draft.asserted_in.insert(graph);
        draft.roles.insert(VizRole::AssertedStatement);
        Ok(())
    }

    fn add_reifier(
        &mut self,
        reifier: TermValue,
        triple: TermValue,
        graph_name: Option<TermValue>,
    ) -> Result<(), VizError> {
        if !self.graph_selected(graph_name.as_ref()) {
            return Ok(());
        }
        let reifier_id = self.term_id(reifier)?;
        self.add_term_role(&reifier_id, VizRole::Reifier);
        let TermValue::Triple { s, p, o } = triple else {
            return Err(VizError::InvalidPredicate(
                VizPredicateError::ReifiesObjectNotTriple { actual: triple },
            ));
        };
        let predicate = predicate_iri(p.into_inner())?;
        let statement = self.statement_id(s.into_inner(), predicate, o.into_inner())?;
        self.add_statement_role(&statement, VizRole::QuotedStatement);
        let graph = self.graph_id(graph_name)?;
        let relation_key = format!("{}|{}|{}", reifier_id.0, statement.0, graph.0);
        let relation = VizRelationId(self.mint_id("relation-reifies", &relation_key)?);
        self.relations.insert(
            relation.clone(),
            VizRelation::Reifies {
                id: relation.clone(),
                reifier: reifier_id,
                statement: statement.clone(),
                graph,
            },
        );
        self.add_reference(&statement, VizReferenceSite::Reification { relation })?;
        Ok(())
    }

    fn add_annotation(
        &mut self,
        reifier: TermValue,
        predicate: &str,
        object: TermValue,
        graph_name: Option<TermValue>,
    ) -> Result<(), VizError> {
        if !self.graph_selected(graph_name.as_ref()) {
            return Ok(());
        }
        let reifier_id = self.term_id(reifier)?;
        self.add_term_role(&reifier_id, VizRole::Reifier);
        let predicate_id = self.term_id(TermValue::Iri(predicate.to_owned()))?;
        self.add_term_role(&predicate_id, VizRole::Predicate);
        self.role_predicates_seen.insert(predicate.to_owned());
        self.apply_role_rules_to_term(&reifier_id, predicate);
        let object_ref = self.value_ref(object)?;
        let graph = self.graph_id(graph_name)?;
        let relation_key = format!(
            "{}|{}|{}|{}",
            reifier_id.0,
            predicate_id.0,
            value_ref_key(&object_ref),
            graph.0
        );
        let relation = VizRelationId(self.mint_id("relation-annotation", &relation_key)?);
        self.relations.insert(
            relation.clone(),
            VizRelation::Annotation {
                id: relation.clone(),
                reifier: reifier_id,
                predicate: predicate_id,
                object: object_ref.clone(),
                graph,
            },
        );
        if let VizValueRef::Statement { id } = object_ref {
            self.add_reference(&id, VizReferenceSite::Annotation { relation })?;
        }
        Ok(())
    }

    fn add_default_graph(&mut self) {
        if !self.graph_selected(None) {
            return;
        }
        self.graphs
            .entry(VizGraphId(DEFAULT_GRAPH_ID.to_owned()))
            .or_insert_with(|| GraphDraft {
                term: None,
                label: "default graph".to_owned(),
            });
        self.graph_by_key.insert(
            "default".to_owned(),
            VizGraphId(DEFAULT_GRAPH_ID.to_owned()),
        );
    }

    fn graph_id(&mut self, graph: Option<TermValue>) -> Result<VizGraphId, VizError> {
        match graph {
            None => Ok(VizGraphId(DEFAULT_GRAPH_ID.to_owned())),
            Some(value) => {
                let key = term_key(&value);
                if let Some(id) = self.graph_by_key.get(&key) {
                    return Ok(id.clone());
                }
                let id = VizGraphId(self.mint_id("graph", &key)?);
                let term = self.value_ref(value)?;
                let label = match &term {
                    VizValueRef::Term { id } => {
                        self.add_term_role(id, VizRole::GraphName);
                        self.terms
                            .get(id)
                            .map_or_else(|| id.0.clone(), |term| term.label.clone())
                    }
                    VizValueRef::Statement { id } => format!("quoted {}", short_id(&id.0)),
                };
                self.graphs.insert(
                    id.clone(),
                    GraphDraft {
                        term: Some(term.clone()),
                        label,
                    },
                );
                self.graph_by_key.insert(key, id.clone());
                if let VizValueRef::Statement { id: statement } = term {
                    self.add_reference(
                        &statement,
                        VizReferenceSite::GraphName { graph: id.clone() },
                    )?;
                    self.add_graph_diagnostic(&id, "triple term appears as a graph name")?;
                } else if self.graph_term_is_generalized(&id) {
                    self.add_graph_diagnostic(&id, "literal appears as a graph name")?;
                }
                Ok(id)
            }
        }
    }

    fn statement_id(
        &mut self,
        subject: TermValue,
        predicate: String,
        object: TermValue,
    ) -> Result<VizStatementId, VizError> {
        let subject_ref = self.value_ref(subject)?;
        let predicate_id = self.predicate_id(predicate)?;
        let object_ref = self.value_ref(object)?;
        self.finish_statement(subject_ref, predicate_id, object_ref)
    }

    /// The term id of a statement's predicate IRI, with its predicate role recorded.
    fn predicate_id(&mut self, predicate: String) -> Result<VizTermId, VizError> {
        let predicate_id = self.term_id(TermValue::Iri(predicate))?;
        self.add_term_role(&predicate_id, VizRole::Predicate);
        Ok(predicate_id)
    }

    /// The statement id of a subject, predicate and object whose references already
    /// exist, minting the statement on first sight.
    fn finish_statement(
        &mut self,
        subject_ref: VizValueRef,
        predicate_id: VizTermId,
        object_ref: VizValueRef,
    ) -> Result<VizStatementId, VizError> {
        let key = statement_key(&subject_ref, &predicate_id, &object_ref);
        if let Some(id) = self.statement_by_key.get(&key) {
            return Ok(id.clone());
        }
        let actual = self.statements.len().saturating_add(1);
        if actual > self.spec.max_statements {
            return Err(VizError::TooLarge {
                limit: "statements",
                actual,
                allowed: self.spec.max_statements,
            });
        }
        let id = VizStatementId(self.mint_id("statement", &key)?);
        let dialect = self.statement_dialect(&subject_ref);
        let nesting_depth = value_ref_depth(&subject_ref, &self.statements)
            .max(value_ref_depth(&object_ref, &self.statements));
        self.statements.insert(
            id.clone(),
            StatementDraft {
                subject: subject_ref.clone(),
                predicate: predicate_id,
                object: object_ref.clone(),
                asserted_in: BTreeSet::new(),
                nesting_depth,
                dialect,
                roles: BTreeSet::new(),
            },
        );
        self.statement_by_key.insert(key, id.clone());
        if let VizValueRef::Statement { id: nested } = subject_ref {
            self.add_reference(
                &nested,
                VizReferenceSite::Statement {
                    statement: id.clone(),
                    position: VizPosition::Subject,
                },
            )?;
        }
        if let VizValueRef::Statement { id: nested } = object_ref {
            self.add_reference(
                &nested,
                VizReferenceSite::Statement {
                    statement: id.clone(),
                    position: VizPosition::Object,
                },
            )?;
        }
        match dialect {
            VizDialect::Rdf12 => {}
            VizDialect::SymmetricRdf12 => self.add_statement_diagnostic(
                &id,
                "viz-dialect-symmetric-subject",
                "triple term appears in subject position",
                dialect,
            )?,
            VizDialect::GeneralizedRdf => self.add_statement_diagnostic(
                &id,
                "viz-dialect-generalized-subject",
                "literal appears in subject position",
                dialect,
            )?,
        }
        Ok(id)
    }

    /// The reference to `value`: a term, or the statement a triple term names.
    ///
    /// A triple term's statement is built over a work list, in the order
    /// [`Self::statement_id`] builds one: its predicate is checked to be an IRI, then
    /// its subject is referenced with its whole nesting, then its predicate, then its
    /// object, and the statement is minted once all three exist.
    fn value_ref(&mut self, value: TermValue) -> Result<VizValueRef, VizError> {
        enum Step {
            Value(TermValue),
            Predicate(String),
            Statement,
        }
        let mut steps: Vec<Step> = vec![Step::Value(value)];
        let mut refs: Vec<VizValueRef> = Vec::new();
        let mut predicates: Vec<VizTermId> = Vec::new();
        while let Some(step) = steps.pop() {
            match step {
                Step::Value(TermValue::Triple { s, p, o }) => {
                    let predicate = predicate_iri(p.into_inner())?;
                    steps.extend([
                        Step::Statement,
                        Step::Value(o.into_inner()),
                        Step::Predicate(predicate),
                        Step::Value(s.into_inner()),
                    ]);
                }
                Step::Value(other) => refs.push(VizValueRef::Term {
                    id: self.term_id(other)?,
                }),
                Step::Predicate(predicate) => predicates.push(self.predicate_id(predicate)?),
                Step::Statement => {
                    let object_ref = refs.pop().expect("a statement's object is referenced");
                    let predicate_id = predicates
                        .pop()
                        .expect("a statement's predicate is referenced");
                    let subject_ref = refs.pop().expect("a statement's subject is referenced");
                    let id = self.finish_statement(subject_ref, predicate_id, object_ref)?;
                    refs.push(VizValueRef::Statement { id });
                }
            }
        }
        Ok(refs
            .pop()
            .expect("the value's own reference is the last one made"))
    }

    fn term_id(&mut self, value: TermValue) -> Result<VizTermId, VizError> {
        let key = term_key(&value);
        if let Some(id) = self.term_by_key.get(&key) {
            return Ok(id.clone());
        }
        let actual = self.terms.len().saturating_add(1);
        if actual > self.spec.max_terms {
            return Err(VizError::TooLarge {
                limit: "terms",
                actual,
                allowed: self.spec.max_terms,
            });
        }
        let id = VizTermId(self.mint_id("term", &key)?);
        let label = label_for_term(&value, self.spec.label_policy, &self.prefixes);
        let value = viz_term_value(value)?;
        self.terms.insert(
            id.clone(),
            TermDraft {
                value,
                label,
                roles: BTreeSet::new(),
            },
        );
        self.term_by_key.insert(key, id.clone());
        Ok(id)
    }

    fn add_term_role(&mut self, id: &VizTermId, role: VizRole) {
        if let Some(term) = self.terms.get_mut(id) {
            term.roles.insert(role);
        }
    }

    fn add_statement_role(&mut self, id: &VizStatementId, role: VizRole) {
        if let Some(statement) = self.statements.get_mut(id) {
            statement.roles.insert(role);
        }
    }

    fn apply_role_rules_to_value(&mut self, statement: &VizStatementId) {
        let Some(draft) = self.statements.get(statement) else {
            return;
        };
        let subject = draft.subject.clone();
        let Some(predicate) = self
            .terms
            .get(&draft.predicate)
            .and_then(|term| match &term.value {
                VizTermValue::Iri { value } => Some(value.clone()),
                _ => None,
            })
        else {
            return;
        };
        for index in 0..self.spec.role_rules.len() {
            let role = self.spec.role_rules[index]
                .predicate_iri
                .eq(&predicate)
                .then(|| self.spec.role_rules[index].role.clone());
            if let Some(role) = role {
                self.add_role_to_value(&subject, role);
            }
        }
    }

    fn apply_role_rules_to_term(&mut self, term: &VizTermId, predicate: &str) {
        for index in 0..self.spec.role_rules.len() {
            let role = self.spec.role_rules[index]
                .predicate_iri
                .eq(predicate)
                .then(|| self.spec.role_rules[index].role.clone());
            if let Some(role) = role {
                self.add_term_role(term, role);
            }
        }
    }

    fn add_role_to_value(&mut self, value: &VizValueRef, role: VizRole) {
        match value {
            VizValueRef::Term { id } => self.add_term_role(id, role),
            VizValueRef::Statement { id } => self.add_statement_role(id, role),
        }
    }

    fn add_reference(
        &mut self,
        statement: &VizStatementId,
        site: VizReferenceSite,
    ) -> Result<(), VizError> {
        let site_key = compact_json(&site)?;
        let id = VizReferenceId(self.mint_id("reference", &format!("{}|{site_key}", statement.0))?);
        self.references.insert(
            id.clone(),
            VizReference {
                id,
                statement: statement.clone(),
                site,
            },
        );
        self.add_statement_role(statement, VizRole::QuotedStatement);
        Ok(())
    }

    fn mint_id(&mut self, prefix: &str, key: &str) -> Result<String, VizError> {
        let id = format!("{prefix}:{}", stable_hash_hex(key));
        if let Some(existing) = self.identity_keys.get(&id) {
            if existing != key {
                return Err(VizError::IdCollision(VizIdentityCollision {
                    identity: id,
                    prefix: prefix.to_owned(),
                    existing_key: existing.clone(),
                    incoming_key: key.to_owned(),
                }));
            }
        } else {
            self.identity_keys.insert(id.clone(), key.to_owned());
        }
        Ok(id)
    }

    fn graph_selected(&self, graph: Option<&TermValue>) -> bool {
        let VizGraphPolicy::Include(selectors) = &self.spec.graph_policy else {
            return true;
        };
        let candidates = match graph {
            None => vec!["default".to_owned(), DEFAULT_GRAPH_ID.to_owned()],
            Some(value) => {
                let key = term_key(value);
                let mut candidates = vec![key.clone(), format!("graph:{}", stable_hash_hex(&key))];
                match value {
                    TermValue::Iri(iri) => {
                        candidates.push(iri.clone());
                        candidates.push(compact_iri(iri).to_owned());
                    }
                    TermValue::Blank { label, .. } => {
                        candidates.push(label.clone());
                        candidates.push(format!("_:{label}"));
                    }
                    TermValue::Literal { lexical_form, .. } => {
                        candidates.push(lexical_form.clone());
                    }
                    TermValue::Triple { .. } => {}
                }
                candidates
            }
        };
        selectors
            .iter()
            .any(|selector| candidates.iter().any(|candidate| candidate == selector))
    }

    fn statement_dialect(&self, subject: &VizValueRef) -> VizDialect {
        match subject {
            VizValueRef::Statement { .. } => VizDialect::SymmetricRdf12,
            VizValueRef::Term { id }
                if self
                    .terms
                    .get(id)
                    .is_some_and(|term| matches!(term.value, VizTermValue::Literal { .. })) =>
            {
                VizDialect::GeneralizedRdf
            }
            VizValueRef::Term { .. } => VizDialect::Rdf12,
        }
    }

    fn graph_term_is_generalized(&self, graph: &VizGraphId) -> bool {
        let Some(GraphDraft {
            term: Some(VizValueRef::Term { id }),
            ..
        }) = self.graphs.get(graph)
        else {
            return false;
        };
        self.terms
            .get(id)
            .is_some_and(|term| matches!(term.value, VizTermValue::Literal { .. }))
    }

    fn add_statement_diagnostic(
        &mut self,
        statement: &VizStatementId,
        code: &str,
        message: &str,
        dialect: VizDialect,
    ) -> Result<(), VizError> {
        let key = format!("{}|{code}", statement.0);
        let id = self.mint_id("diagnostic", &key)?;
        self.diagnostics.insert(
            id.clone(),
            VizDiagnostic {
                id,
                code: code.to_owned(),
                message: message.to_owned(),
                target: Some(statement.0.clone()),
                dialect,
            },
        );
        Ok(())
    }

    fn add_graph_diagnostic(&mut self, graph: &VizGraphId, message: &str) -> Result<(), VizError> {
        let code = "viz-dialect-generalized-graph-name";
        let key = format!("{}|{code}", graph.0);
        let id = self.mint_id("diagnostic", &key)?;
        self.diagnostics.insert(
            id.clone(),
            VizDiagnostic {
                id,
                code: code.to_owned(),
                message: message.to_owned(),
                target: Some(graph.0.clone()),
                dialect: VizDialect::GeneralizedRdf,
            },
        );
        Ok(())
    }

    fn apply_focus(&mut self) -> Result<(), VizError> {
        let Some(focus) = self.spec.focus.as_deref() else {
            return Ok(());
        };
        let mut term_matches = self
            .terms
            .iter()
            .filter_map(|(id, term)| term_matches_focus(id, term, focus).then_some(id.clone()))
            .collect::<Vec<_>>();
        let mut statement_matches = self
            .statement_by_key
            .iter()
            .filter_map(|(key, id)| {
                (id.0 == focus || key == focus || short_id(&id.0) == focus).then_some(id.clone())
            })
            .collect::<Vec<_>>();
        term_matches.sort();
        term_matches.dedup();
        statement_matches.sort();
        statement_matches.dedup();
        match term_matches.len() + statement_matches.len() {
            0 => Err(VizError::UnknownFocus(focus.to_owned())),
            1 => {
                if let Some(id) = term_matches.first() {
                    self.add_term_role(id, VizRole::Focus);
                } else if let Some(id) = statement_matches.first() {
                    self.add_statement_role(id, VizRole::Focus);
                }
                Ok(())
            }
            _ => Err(VizError::AmbiguousFocus(VizFocusAmbiguity {
                focus: focus.to_owned(),
                term_matches,
                statement_matches,
            })),
        }
    }

    fn validate_spec(&self) -> Result<(), VizError> {
        let mut prefixes = BTreeMap::new();
        let mut namespaces = BTreeMap::new();
        for (index, mapping) in self.spec.vocabulary.iter().enumerate() {
            if mapping.prefix.is_empty() || mapping.namespace.is_empty() {
                return Err(VizError::InvalidVocabulary(
                    VizVocabularyError::EmptyMapping {
                        index,
                        prefix: mapping.prefix.clone(),
                        namespace: mapping.namespace.clone(),
                    },
                ));
            }
            if let Some(previous_index) = prefixes.insert(&mapping.prefix, index)
                && self.spec.vocabulary[previous_index].namespace != mapping.namespace
            {
                return Err(VizError::InvalidVocabulary(
                    VizVocabularyError::PrefixConflict {
                        index,
                        previous_index,
                        prefix: mapping.prefix.clone(),
                        existing_namespace: self.spec.vocabulary[previous_index].namespace.clone(),
                        incoming_namespace: mapping.namespace.clone(),
                    },
                ));
            }
            if let Some(previous_index) = namespaces.insert(&mapping.namespace, index)
                && self.spec.vocabulary[previous_index].prefix != mapping.prefix
            {
                return Err(VizError::InvalidVocabulary(
                    VizVocabularyError::NamespaceConflict {
                        index,
                        previous_index,
                        namespace: mapping.namespace.clone(),
                        existing_prefix: self.spec.vocabulary[previous_index].prefix.clone(),
                        incoming_prefix: mapping.prefix.clone(),
                    },
                ));
            }
        }
        if let VizGraphPolicy::Include(selectors) = &self.spec.graph_policy
            && let Some(index) = selectors.iter().position(String::is_empty)
        {
            return Err(VizError::InvalidSpec(VizSpecError::EmptyGraphSelector {
                index,
            }));
        }
        let field_count = self.spec.table_fields.iter().collect::<BTreeSet<_>>().len();
        if field_count != self.spec.table_fields.len() {
            let (field, first_index, index) = self
                .spec
                .table_fields
                .iter()
                .enumerate()
                .find_map(|(index, field)| {
                    self.spec.table_fields[..index]
                        .iter()
                        .position(|previous| previous == field)
                        .map(|first_index| (*field, first_index, index))
                })
                .expect("INVARIANT: fewer distinct fields than requested implies a duplicate");
            return Err(VizError::InvalidSpec(VizSpecError::DuplicateTableField {
                field,
                first_index,
                index,
                actual: self.spec.table_fields.len(),
                unique: field_count,
            }));
        }
        for rule in &self.spec.role_rules {
            if !self.role_predicates_seen.contains(&rule.predicate_iri)
                && !self
                    .terms
                    .values()
                    .any(|term| matches!(&term.value, VizTermValue::Iri { value } if value == &rule.predicate_iri))
            {
                return Err(VizError::UnknownRolePredicate(rule.predicate_iri.clone()));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<VizProjection, VizError> {
        self.validate_spec()?;
        self.apply_focus()?;
        if self.statements.len() > self.spec.max_statements {
            return Err(VizError::TooLarge {
                limit: "statements",
                actual: self.statements.len(),
                allowed: self.spec.max_statements,
            });
        }
        if self.terms.len() > self.spec.max_terms {
            return Err(VizError::TooLarge {
                limit: "terms",
                actual: self.terms.len(),
                allowed: self.spec.max_terms,
            });
        }

        let mut relation_by_reifier: BTreeMap<VizTermId, usize> = BTreeMap::new();
        let mut reifiers_by_statement: BTreeMap<VizStatementId, BTreeSet<VizTermId>> =
            BTreeMap::new();
        for relation in self.relations.values() {
            match relation {
                VizRelation::Reifies {
                    reifier, statement, ..
                } => {
                    reifiers_by_statement
                        .entry(statement.clone())
                        .or_default()
                        .insert(reifier.clone());
                }
                VizRelation::Annotation { reifier, .. } => {
                    *relation_by_reifier.entry(reifier.clone()).or_default() += 1;
                }
            }
        }

        for (statement, reifiers) in &reifiers_by_statement {
            if let Some(draft) = self.statements.get_mut(statement)
                && reifiers
                    .iter()
                    .any(|reifier| relation_by_reifier.contains_key(reifier))
            {
                draft.roles.insert(VizRole::AnnotatedStatement);
            }
        }

        let incoming_by_statement = incoming_reference_counts(self.references.values());

        let terms = self
            .terms
            .into_iter()
            .map(|(id, draft)| VizTerm {
                id,
                value: draft.value,
                label: draft.label,
                roles: draft.roles.into_iter().collect(),
            })
            .collect();

        let statements: Vec<VizStatement> = self
            .statements
            .iter()
            .map(|(id, draft)| VizStatement {
                id: id.clone(),
                subject: draft.subject.clone(),
                predicate: draft.predicate.clone(),
                object: draft.object.clone(),
                asserted_in: draft.asserted_in.iter().cloned().collect(),
                nesting_depth: draft.nesting_depth,
                incoming_references: incoming_by_statement.get(id).copied().unwrap_or_default(),
                dialect: draft.dialect,
                roles: draft.roles.iter().cloned().collect(),
            })
            .collect();

        let assertions = self
            .assertions
            .into_iter()
            .map(|(id, draft)| VizAssertion {
                id,
                statement: draft.statement,
                graph: draft.graph,
            })
            .collect();

        let relations = self.relations.into_values().collect();

        let graphs = self
            .graphs
            .into_iter()
            .map(|(id, draft)| VizGraph {
                id,
                term: draft.term,
                label: draft.label,
            })
            .collect();

        let references = self.references.into_values().collect();

        let table_rows = statements
            .iter()
            .map(|statement| {
                let reifiers = reifiers_by_statement
                    .get(&statement.id)
                    .cloned()
                    .unwrap_or_default();
                let annotation_count = reifiers
                    .iter()
                    .map(|reifier| {
                        relation_by_reifier
                            .get(reifier)
                            .copied()
                            .unwrap_or_default()
                    })
                    .sum();
                VizTableRow {
                    statement: statement.id.clone(),
                    asserted_in: statement.asserted_in.clone(),
                    reifier_count: reifiers.len(),
                    annotation_count,
                    referenced_by: statement.incoming_references,
                    depth: statement.nesting_depth,
                }
            })
            .collect();

        let table = VizTable {
            fields: self.spec.table_fields.clone(),
            rows: table_rows,
        };

        Ok(VizProjection {
            terms,
            statements,
            assertions,
            relations,
            graphs,
            references,
            table,
            diagnostics: self.diagnostics.into_values().collect(),
        })
    }
}

fn incoming_reference_counts<'a>(
    references: impl Iterator<Item = &'a VizReference>,
) -> BTreeMap<VizStatementId, u32> {
    let mut counts: BTreeMap<VizStatementId, u32> = BTreeMap::new();
    for reference in references {
        let count = counts.entry(reference.statement.clone()).or_default();
        *count = count.saturating_add(1);
    }
    counts
}

/// Check the actual annotation boundary without weakening frozen dataset validity.
fn annotation_predicate_iri(
    dataset: &RdfDataset,
    predicate: purrdf_core::TermId,
) -> Result<String, VizError> {
    match dataset.resolve(predicate) {
        TermRef::Iri(iri) => Ok(iri.to_owned()),
        _ => Err(VizError::InvalidPredicate(
            VizPredicateError::DatasetAnnotation {
                predicate_id: predicate,
                actual: dataset.term_value(predicate),
            },
        )),
    }
}

fn predicate_iri(value: TermValue) -> Result<String, VizError> {
    match value {
        TermValue::Iri(iri) => Ok(iri),
        other => Err(VizError::InvalidPredicate(VizPredicateError::ExpectedIri {
            actual: other,
        })),
    }
}

fn viz_term_value(value: TermValue) -> Result<VizTermValue, VizError> {
    match value {
        TermValue::Iri(value) => Ok(VizTermValue::Iri { value }),
        TermValue::Blank { label, scope } => Ok(VizTermValue::Blank {
            label,
            scope: scope.ordinal(),
        }),
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => Ok(VizTermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        }),
        actual @ TermValue::Triple { .. } => Err(VizError::InvalidPredicate(
            VizPredicateError::TripleAsOrdinaryTerm { actual },
        )),
    }
}

fn statement_key(subject: &VizValueRef, predicate: &VizTermId, object: &VizValueRef) -> String {
    format!(
        "s={} p={} o={}",
        value_ref_key(subject),
        predicate.0,
        value_ref_key(object)
    )
}

fn value_ref_key(value: &VizValueRef) -> &str {
    match value {
        VizValueRef::Term { id } => &id.0,
        VizValueRef::Statement { id } => &id.0,
    }
}

fn value_ref_depth(
    value: &VizValueRef,
    statements: &BTreeMap<VizStatementId, StatementDraft>,
) -> u32 {
    match value {
        VizValueRef::Term { .. } => 0,
        VizValueRef::Statement { id } => statements
            .get(id)
            .map_or(1, |statement| statement.nesting_depth + 1),
    }
}

fn term_key(value: &TermValue) -> String {
    let mut out = String::new();
    write_term_key(value, &mut out).expect("writing to String cannot fail");
    out
}

/// Write `value`'s key, each triple term spelled `triple(s|p|o)` over
/// [`TermValue::try_write_nested`]'s work list.
fn write_term_key(value: &TermValue, out: &mut String) -> fmt::Result {
    value.try_write_nested(out, "triple(", "|", ")", write_leaf_key, |out, text| {
        out.write_str(text)
    })
}

/// Write the key of a term that is not a triple term.
fn write_leaf_key(out: &mut String, value: &TermValue) -> fmt::Result {
    match value {
        TermValue::Iri(iri) => {
            out.write_str("iri:")?;
            write_json_string(iri, out);
            Ok(())
        }
        TermValue::Blank { label, scope } => {
            write!(out, "blank:{}:", scope.ordinal())?;
            write_json_string(label, out);
            Ok(())
        }
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => {
            out.write_str("literal:")?;
            write_json_string(lexical_form, out);
            out.write_char(':')?;
            write_json_string(datatype, out);
            out.write_char(':')?;
            if let Some(language) = language {
                write_json_string(language, out);
            }
            out.write_char(':')?;
            if let Some(direction) = direction {
                out.write_str(direction.as_str())?;
            }
            Ok(())
        }
        TermValue::Triple { .. } => unreachable!("a triple term is written from its components"),
    }
}

fn write_json_string(value: &str, out: &mut String) {
    purrdf_lex::json_escape::push_string(
        out,
        value,
        purrdf_lex::json_escape::JsonEscapes::ShortForms,
    );
}

fn label_for_term(value: &TermValue, policy: VizLabelPolicy, prefixes: &PrefixMap) -> String {
    match (policy, value) {
        (VizLabelPolicy::Full, _) => full_term_label(value),
        (_, TermValue::Iri(value)) => {
            purrdf_iri::contract(value, prefixes).unwrap_or_else(|| compact_iri(value).to_owned())
        }
        // Visualization label only (rendered node text, not Turtle): the scope
        // qualification is shown for node identity, but label syntax is not
        // enforced here — egress validation lives in the codec serializers.
        (_, TermValue::Blank { label, scope }) => format!("_:{}", scope.qualify_label(label)),
        // The lexical form between quotes, escaped as a literal body is, so a `"`
        // or a line break inside it cannot end the label's quoted text early.
        (_, TermValue::Literal { lexical_form, .. }) => {
            let mut label = String::with_capacity(lexical_form.len() + 2);
            label.push('"');
            literal_escape::write(lexical_form, Carrier::Canonical, &mut label);
            label.push('"');
            label
        }
        (_, TermValue::Triple { .. }) => "quoted triple".to_owned(),
    }
}

/// The full label of `value`: its RDF 1.2 term syntax ([`term_syntax`]), each triple
/// term spelled `<<( s p o )>>` over [`TermValue::try_write_nested`]'s work list.
fn full_term_label(value: &TermValue) -> String {
    let mut out = String::new();
    let written = value.try_write_nested(
        &mut out,
        FULL_LABEL_TRIPLE_OPEN,
        " ",
        FULL_LABEL_TRIPLE_CLOSE,
        |out, leaf| {
            write_full_leaf_label(leaf, out);
            Ok::<(), core::convert::Infallible>(())
        },
        |out, text| {
            out.push_str(text);
            Ok(())
        },
    );
    match written {
        Ok(()) => out,
    }
}

/// [`term_syntax::TRIPLE_TERM_OPEN`] and the space inside it.
const FULL_LABEL_TRIPLE_OPEN: &str = "<<( ";
/// The space inside [`term_syntax::TRIPLE_TERM_CLOSE`], and the delimiter.
const FULL_LABEL_TRIPLE_CLOSE: &str = " )>>";

/// Append the full label of a term that is not a triple term.
fn write_full_leaf_label(value: &TermValue, out: &mut String) {
    match value {
        TermValue::Iri(iri) => term_syntax::write_iri(iri, out),
        // Visualization string, not Turtle — the scope-qualified label is shown for
        // node identity and its syntax is deliberately not enforced on this
        // display-only surface.
        TermValue::Blank { label, scope } => {
            term_syntax::write_blank(&scope.qualify_label(label), out);
        }
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => term_syntax::write_literal(
            lexical_form,
            datatype,
            language.as_deref(),
            direction.map(RdfTextDirection::as_str),
            out,
        ),
        TermValue::Triple { .. } => unreachable!("a triple term is written from its components"),
    }
}

fn term_matches_focus(id: &VizTermId, term: &TermDraft, focus: &str) -> bool {
    if id.0 == focus || term.label == focus {
        return true;
    }
    match &term.value {
        VizTermValue::Iri { value } => value == focus,
        VizTermValue::Blank { label, .. } => label == focus || format!("_:{label}") == focus,
        VizTermValue::Literal { lexical_form, .. } => lexical_form == focus,
    }
}

fn short_id(id: &str) -> String {
    id.rsplit(':')
        .next()
        .map_or_else(|| id.to_owned(), |suffix| suffix.chars().take(8).collect())
}

/// The IRI's local name ([`purrdf_iri::local_name`]), or the whole IRI when it ends in
/// a delimiter and so has none to show.
fn compact_iri(iri: &str) -> &str {
    Some(purrdf_iri::local_name(iri))
        .filter(|local| !local.is_empty())
        .unwrap_or(iri)
}

/// Compute a deterministic non-cryptographic hash over text: the FNV-1a 64-bit
/// digest ([`purrdf_hash::fnv::fnv1a64`]) of its UTF-8 bytes, as sixteen
/// lowercase hexadecimal digits.
pub fn stable_hash_hex(input: &str) -> String {
    format!("{:016x}", purrdf_hash::fnv::fnv1a64(input.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RdfDatasetBuilder, RdfLiteral};
    use purrdf_core::TermBox;

    const EX: &str = "https://example.org/";
    const KNOWS: &str = "https://example.org/knows";
    const CLAIM: &str = "https://example.org/claim";
    const CAROL: &str = "https://example.org/carol";
    const ATTRIBUTED_TO: &str = "https://example.org/attributedTo";
    const CONFIDENCE: &str = "https://example.org/confidence";

    fn iri(value: &str) -> TermValue {
        TermValue::Iri(format!("{EX}{value}"))
    }

    fn example_dataset() -> std::sync::Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let alice = b.intern_iri(&format!("{EX}alice")).unwrap();
        let bob = b.intern_iri(&format!("{EX}bob")).unwrap();
        let knows = b.intern_iri(KNOWS).unwrap();
        let claim = b.intern_iri(CLAIM).unwrap();
        let carol = b.intern_iri(CAROL).unwrap();
        let attributed_to = b.intern_iri(ATTRIBUTED_TO).unwrap();
        let confidence = b.intern_iri(CONFIDENCE).unwrap();
        let confidence_value = b
            .intern_literal(RdfLiteral::typed(
                "0.8",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        let statement = b.intern_triple(alice, knows, bob).unwrap();
        b.push_quad(alice, knows, bob, None).unwrap();
        b.push_reifier(claim, statement).unwrap();
        b.push_annotation(claim, attributed_to, carol).unwrap();
        b.push_annotation(claim, confidence, confidence_value)
            .unwrap();
        b.freeze().expect("valid dataset")
    }

    #[test]
    fn projection_separates_assertion_statement_reifier_and_annotations() {
        let ds = example_dataset();
        let projection = project_dataset(&ds, &VizSpec::default()).expect("project");
        assert_eq!(projection.statements.len(), 1);
        assert_eq!(projection.assertions.len(), 1);
        assert_eq!(projection.relations.len(), 3);
        let statement = &projection.statements[0];
        assert_eq!(statement.asserted_in.len(), 1);
        assert_eq!(statement.incoming_references, 1);
        assert!(statement.roles.contains(&VizRole::AssertedStatement));
        assert!(statement.roles.contains(&VizRole::AnnotatedStatement));
        let row = &projection.table.rows[0];
        assert_eq!(row.reifier_count, 1);
        assert_eq!(row.annotation_count, 2);
    }

    /// Defensive dataset predicates retain both semantic values and the native
    /// shallow IDs needed to reproduce their original presentation after drop.
    #[test]
    fn dataset_predicate_refusals_retain_values_and_shallow_ids() {
        use purrdf_core::BlankScope;
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_alloc_probe::CurrentThreadWindow;
        use thin_rust_error::ErrorValue;

        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}s")).unwrap();
        let p = b.intern_iri(KNOWS).unwrap();
        let blank = b.intern_blank("node", BlankScope(u32::MAX)).unwrap();
        let literal = b
            .intern_literal(RdfLiteral {
                lexical_form: "مرحبا\n\"x\"".to_owned(),
                datatype: None,
                language: Some("ar".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        let triple = b.intern_triple(s, p, literal).unwrap();
        for o in [blank, literal, triple] {
            b.push_quad(s, p, o, None).unwrap();
        }
        let dataset = b.freeze().expect("valid frozen dataset");
        let TermRef::Literal { datatype, .. } = dataset.resolve(literal) else {
            panic!("literal fixture")
        };
        let spec = VizSpec::default();
        assert!(project_dataset(&dataset, &spec).is_ok());
        assert_eq!(annotation_predicate_iri(&dataset, p).unwrap(), KNOWS);
        let cases = [
            (blank, vec![]),
            (literal, vec![("datatype_index", datatype.index())]),
            (
                triple,
                vec![
                    ("subject_index", s.index()),
                    ("predicate_index", p.index()),
                    ("object_index", literal.index()),
                ],
            ),
        ];
        let mut refusals = Vec::new();
        for (predicate, expected_ids) in cases {
            let expected = dataset.term_value(predicate);
            let original_ref = format!("{:?}", dataset.resolve(predicate));
            let message = format!("visualization predicate {original_ref:?} is not an IRI");
            let error = ProjectionBuilder::new(&spec)
                .add_dataset_quad(
                    &dataset,
                    QuadIds {
                        s,
                        p: predicate,
                        o: s,
                        g: None,
                    },
                )
                .expect_err("non-IRI predicate");
            refusals.push((predicate, expected, expected_ids, message, error));
        }
        let annotation_value = dataset.term_value(literal);
        let annotation_key = term_key(&annotation_value);
        let annotation = annotation_predicate_iri(&dataset, literal).unwrap_err();
        drop(dataset);

        for (predicate, expected, expected_ids, message, error) in refusals {
            assert_eq!(error.to_string(), message);
            let cause = std::error::Error::source(&error)
                .unwrap()
                .downcast_ref::<VizPredicateError>()
                .unwrap();
            let VizPredicateError::DatasetQuad {
                predicate_id,
                actual,
            } = cause
            else {
                panic!("original quad predicate cause")
            };
            assert_eq!(*predicate_id, predicate);
            assert_eq!(actual.actual(), &expected);
            let buffers = std::array::from_fn::<_, 5, _>(|_| Vec::with_capacity(32));
            let [
                outer_events,
                cause_events,
                snapshot_events,
                ids_events,
                term_events,
            ] = buffers;
            let window = CurrentThreadWindow::open();
            let outer = Capture::read_with_buffer(&error, outer_events);
            let ErrorValue::Cause(cause) = outer.field("cause") else {
                panic!("native cause")
            };
            let native = Capture::read_with_buffer(cause, cause_events);
            let ErrorValue::Record(snapshot) = native.field("actual") else {
                panic!("snapshot")
            };
            let snapshot = Capture::read_with_buffer(snapshot, snapshot_events);
            let ErrorValue::Record(ids) = snapshot.field("ids") else {
                panic!("native IDs")
            };
            let ids = Capture::read_with_buffer(ids, ids_events);
            let ErrorValue::Record(term) = snapshot.field("actual") else {
                panic!("native term")
            };
            let term = Capture::read_with_buffer(term, term_events);
            let measured = window.close();
            assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
            assert_eq!(native.code, "rdf-viz-quad-predicate");
            assert!(
                matches!(native.field("predicate_index"), ErrorValue::Unsigned(index)
                if index == predicate.index() as u128)
            );
            for (name, index) in expected_ids {
                assert!(
                    matches!(ids.field(name), ErrorValue::Unsigned(actual) if actual == index as u128)
                );
            }
            match expected {
                TermValue::Blank { .. } => {
                    assert!(matches!(term.field("label"), ErrorValue::Text("node")));
                    assert!(
                        matches!(term.field("scope"), ErrorValue::Unsigned(value) if value == u128::from(u32::MAX))
                    );
                }
                TermValue::Literal { .. } => {
                    assert!(matches!(
                        term.field("lexical_form"),
                        ErrorValue::Text("مرحبا\n\"x\"")
                    ));
                    assert!(matches!(term.field("language"), ErrorValue::Text("ar")));
                    assert!(matches!(term.field("direction"), ErrorValue::Code("rtl")));
                }
                TermValue::Triple { .. } => {
                    let ErrorValue::Record(object) = term.field("object") else {
                        panic!("owned child")
                    };
                    assert!(matches!(
                        Capture::read(object).field("lexical_form"),
                        ErrorValue::Text("مرحبا\n\"x\"")
                    ));
                }
                TermValue::Iri(_) => panic!("non-IRI fixtures"),
            }
        }
        assert_eq!(
            annotation.to_string(),
            format!("visualization predicate {annotation_key:?} is not an IRI")
        );
        let cause = std::error::Error::source(&annotation)
            .unwrap()
            .downcast_ref::<VizPredicateError>()
            .unwrap();
        assert!(
            matches!(cause, VizPredicateError::DatasetAnnotation { predicate_id, actual }
            if *predicate_id == literal && *actual == annotation_value)
        );
        assert_eq!(Capture::read(cause).code, "rdf-viz-annotation-predicate");
    }

    /// Owned kind refusals move the original value without rendering a key;
    /// graph filtering and reifier admission still precede object-kind checks.
    #[test]
    fn owned_predicate_refusals_move_values_without_rendering() {
        use purrdf_core::BlankScope;
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_alloc_probe::CurrentThreadWindow;
        use thin_rust_error::ErrorValue;

        let actual = TermValue::Blank {
            label: "é猫".to_owned(),
            scope: BlankScope(u32::MAX),
        };
        let TermValue::Blank { label, .. } = &actual else {
            panic!("blank fixture")
        };
        let original_label = label.as_ptr();
        let key = term_key(&actual);
        let [outer_events, cause_events, term_events] =
            std::array::from_fn::<_, 3, _>(|_| Vec::with_capacity(32));
        let window = CurrentThreadWindow::open();
        let error = predicate_iri(actual).unwrap_err();
        let outer = Capture::read_with_buffer(&error, outer_events);
        let ErrorValue::Cause(cause) = outer.field("cause") else {
            panic!("native cause")
        };
        let cause = Capture::read_with_buffer(cause, cause_events);
        let ErrorValue::Record(term) = cause.field("actual") else {
            panic!("native owner")
        };
        let term = Capture::read_with_buffer(term, term_events);
        let measured = window.close();
        assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
        assert_eq!(cause.code, "rdf-viz-predicate-not-iri");
        assert!(
            matches!(term.field("scope"), ErrorValue::Unsigned(scope) if scope == u128::from(u32::MAX))
        );
        let VizError::InvalidPredicate(VizPredicateError::ExpectedIri {
            actual: TermValue::Blank { label, .. },
        }) = &error
        else {
            panic!("retained original blank")
        };
        assert_eq!(label.as_ptr(), original_label);
        assert_eq!(
            error.to_string(),
            format!("visualization predicate {key:?} is not an IRI")
        );
        assert_eq!(
            predicate_iri(TermValue::Iri(" no grammar parse ".to_owned())).unwrap(),
            " no grammar parse "
        );

        let triple = TermValue::Triple {
            s: TermBox::new(iri("s")),
            p: TermBox::new(iri("p")),
            o: TermBox::new(iri("o")),
        };
        let expected = triple.clone();
        let window = CurrentThreadWindow::open();
        let ordinary = viz_term_value(triple).unwrap_err();
        let measured = window.close();
        assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
        assert!(
            matches!(&ordinary, VizError::InvalidPredicate(VizPredicateError::TripleAsOrdinaryTerm { actual }) if *actual == expected)
        );
        assert_eq!(
            ordinary.to_string(),
            "visualization predicate \"triple terms are represented as statements, not ordinary terms\" is not an IRI"
        );
        assert_eq!(
            Capture::read(&ordinary).child("cause").code,
            "rdf-viz-triple-as-ordinary-term"
        );

        let spec = VizSpec::default();
        let object = iri("not-a-triple");
        let expected = object.clone();
        let mut builder = ProjectionBuilder::new(&spec);
        let reifies = builder.add_reifier(iri("claim"), object, None).unwrap_err();
        drop(builder);
        assert!(
            matches!(&reifies, VizError::InvalidPredicate(VizPredicateError::ReifiesObjectNotTriple { actual }) if *actual == expected)
        );
        assert_eq!(
            reifies.to_string(),
            "visualization predicate \"rdf:reifies object must be a triple term\" is not an IRI"
        );
        assert_eq!(
            Capture::read(&reifies).child("cause").code,
            "rdf-viz-reifies-object-not-triple"
        );
        let filtered = VizSpec {
            graph_policy: VizGraphPolicy::Include(vec!["other".to_owned()]),
            ..VizSpec::default()
        };
        assert!(
            ProjectionBuilder::new(&filtered)
                .add_reifier(iri("claim"), iri("not-a-triple"), None)
                .is_ok()
        );
        let limited = VizSpec {
            max_terms: 0,
            ..VizSpec::default()
        };
        assert!(matches!(
            ProjectionBuilder::new(&limited).add_reifier(iri("claim"), iri("not-a-triple"), None),
            Err(VizError::TooLarge { .. })
        ));
    }

    #[test]
    fn quoted_only_triple_is_not_asserted() {
        let input = VizGraphInput {
            reifiers: vec![VizInputReifier {
                reifier: iri("claim"),
                statement: VizInputStatement {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                },
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        assert_eq!(projection.statements.len(), 1);
        assert_eq!(projection.assertions, [] as [_; 0]);
        assert_eq!(projection.statements[0].asserted_in, [] as [_; 0]);
        assert!(
            !projection.statements[0]
                .roles
                .contains(&VizRole::AnnotatedStatement)
        );
    }

    #[test]
    fn one_reifier_can_cover_multiple_statements() {
        let input = VizGraphInput {
            reifiers: vec![
                VizInputReifier {
                    reifier: iri("claim"),
                    statement: VizInputStatement {
                        subject: iri("alice"),
                        predicate: KNOWS.to_owned(),
                        object: iri("bob"),
                    },
                    graph_name: None,
                },
                VizInputReifier {
                    reifier: iri("claim"),
                    statement: VizInputStatement {
                        subject: iri("bob"),
                        predicate: KNOWS.to_owned(),
                        object: iri("carol"),
                    },
                    graph_name: None,
                },
            ],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        assert_eq!(projection.statements.len(), 2);
        assert_eq!(
            projection
                .table
                .rows
                .iter()
                .map(|row| row.reifier_count)
                .sum::<usize>(),
            2
        );
    }

    #[test]
    fn directional_literals_keep_direction() {
        let mut lit = RdfLiteral::language_tagged("مرحبا", "ar");
        lit.direction = Some(RdfTextDirection::Rtl);
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: iri("alice"),
                predicate: format!("{EX}says"),
                object: TermValue::Literal {
                    lexical_form: lit.lexical_form,
                    datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
                    language: Some("ar".to_owned()),
                    direction: Some(RdfTextDirection::Rtl),
                },
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        let term = projection
            .terms
            .iter()
            .find(|term| {
                matches!(
                    &term.value,
                    VizTermValue::Literal {
                        direction: Some(VizTextDirection::Rtl),
                        ..
                    }
                )
            })
            .expect("directional literal");
        assert_eq!(term.label, "\"مرحبا\"");
    }

    #[test]
    fn triple_term_subject_gets_symmetric_dialect_diagnostic() {
        let nested = TermValue::Triple {
            s: TermBox::new(iri("alice")),
            p: TermBox::new(TermValue::Iri(KNOWS.to_owned())),
            o: TermBox::new(iri("bob")),
        };
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: nested,
                predicate: format!("{EX}reportedBy"),
                object: iri("carol"),
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        assert!(
            projection
                .diagnostics
                .iter()
                .any(|diag| diag.code == "viz-dialect-symmetric-subject")
        );
        assert!(
            projection
                .statements
                .iter()
                .any(|statement| statement.dialect == VizDialect::SymmetricRdf12)
        );
    }

    #[test]
    fn invalid_role_rule_hard_errors() {
        let spec = VizSpec {
            role_rules: vec![VizRoleRule {
                predicate_iri: format!("{EX}missing"),
                role: VizRole::Custom("important".to_owned()),
            }],
            ..VizSpec::default()
        };
        let err = project_graph_input(&VizGraphInput::default(), &spec).expect_err("bad spec");
        assert!(matches!(err, VizError::UnknownRolePredicate(_)));
    }

    #[test]
    fn role_rules_apply_to_assertion_subjects_and_annotation_reifiers() {
        let important = VizRole::Custom("important".to_owned());
        let reviewed = VizRole::Custom("reviewed".to_owned());
        let spec = VizSpec {
            role_rules: vec![
                VizRoleRule {
                    predicate_iri: KNOWS.to_owned(),
                    role: important.clone(),
                },
                VizRoleRule {
                    predicate_iri: ATTRIBUTED_TO.to_owned(),
                    role: reviewed.clone(),
                },
            ],
            ..VizSpec::default()
        };
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: iri("alice"),
                predicate: KNOWS.to_owned(),
                object: iri("bob"),
                graph_name: None,
            }],
            reifiers: vec![VizInputReifier {
                reifier: iri("claim"),
                statement: VizInputStatement {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                },
                graph_name: None,
            }],
            annotations: vec![VizInputAnnotation {
                reifier: iri("claim"),
                predicate: ATTRIBUTED_TO.to_owned(),
                object: iri("carol"),
                graph_name: None,
            }],
        };
        let projection = project_graph_input(&input, &spec).expect("project");
        let alice = projection
            .terms
            .iter()
            .find(|term| term.label == "alice")
            .expect("alice term");
        assert!(alice.roles.contains(&important));
        let claim = projection
            .terms
            .iter()
            .find(|term| term.label == "claim")
            .expect("claim term");
        assert!(claim.roles.contains(&reviewed));
    }

    #[test]
    fn graph_like_inputs_are_deterministic() {
        let input = VizGraphInput {
            quads: vec![
                VizInputQuad {
                    subject: iri("bob"),
                    predicate: KNOWS.to_owned(),
                    object: iri("carol"),
                    graph_name: None,
                },
                VizInputQuad {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                    graph_name: None,
                },
            ],
            ..VizGraphInput::default()
        };
        let a = project_graph_input(&input, &VizSpec::default()).expect("project");
        let b = project_graph_input(&input, &VizSpec::default()).expect("project");
        assert_eq!(a, b);
    }

    #[test]
    fn asserted_only_statement_is_not_quoted() {
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: iri("alice"),
                predicate: KNOWS.to_owned(),
                object: iri("bob"),
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        let statement = &projection.statements[0];
        assert!(statement.roles.contains(&VizRole::AssertedStatement));
        assert!(!statement.roles.contains(&VizRole::QuotedStatement));
        assert_eq!(statement.incoming_references, 0);
    }

    #[test]
    fn structural_ids_and_projection_are_input_order_independent() {
        let first = rich_input();
        let mut reversed = first.clone();
        reversed.quads.reverse();
        reversed.reifiers.reverse();
        reversed.annotations.reverse();
        let a = project_graph_input(&first, &VizSpec::default()).expect("project first");
        let b = project_graph_input(&reversed, &VizSpec::default()).expect("project reversed");
        assert_eq!(a, b);
        assert!(
            a.terms
                .iter()
                .all(|term| term.id.0.starts_with("term:") && term.id.0.len() == 21)
        );
        assert!(a.statements.iter().all(|statement| {
            statement.id.0.starts_with("statement:") && statement.id.0.len() == 26
        }));
    }

    #[test]
    fn references_record_exact_containing_sites() {
        let nested = TermValue::Triple {
            s: TermBox::new(iri("alice")),
            p: TermBox::new(TermValue::Iri(KNOWS.to_owned())),
            o: TermBox::new(iri("bob")),
        };
        let input = VizGraphInput {
            quads: vec![
                VizInputQuad {
                    subject: nested.clone(),
                    predicate: format!("{EX}reportedBy"),
                    object: iri("carol"),
                    graph_name: None,
                },
                VizInputQuad {
                    subject: iri("carol"),
                    predicate: format!("{EX}disputes"),
                    object: nested,
                    graph_name: None,
                },
            ],
            reifiers: vec![VizInputReifier {
                reifier: iri("claim"),
                statement: VizInputStatement {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                },
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        let inner = projection
            .statements
            .iter()
            .find(|statement| {
                projection
                    .terms
                    .iter()
                    .find(|term| term.id == statement.predicate)
                    .is_some_and(|term| term.label == "knows")
            })
            .expect("inner statement");
        let sites = projection
            .references
            .iter()
            .filter(|reference| reference.statement == inner.id)
            .map(|reference| &reference.site)
            .collect::<Vec<_>>();
        assert_eq!(sites.len(), 3);
        assert!(sites.iter().any(|site| matches!(
            site,
            VizReferenceSite::Statement {
                position: VizPosition::Subject,
                ..
            }
        )));
        assert!(sites.iter().any(|site| matches!(
            site,
            VizReferenceSite::Statement {
                position: VizPosition::Object,
                ..
            }
        )));
        assert!(
            sites
                .iter()
                .any(|site| matches!(site, VizReferenceSite::Reification { .. }))
        );
        assert_eq!(inner.incoming_references, 3);
    }

    #[test]
    fn incoming_reference_counts_visit_each_reference_once() {
        use std::cell::Cell;

        let projection = project_graph_input(&rich_input(), &VizSpec::default()).expect("project");
        let visits = Cell::new(0_u32);
        let counts = incoming_reference_counts(projection.references.iter().inspect(|_| {
            visits.set(visits.get().saturating_add(1));
        }));

        assert_eq!(
            visits.get(),
            u32::try_from(projection.references.len()).expect("fixture fits in u32")
        );
        for statement in &projection.statements {
            assert_eq!(
                counts.get(&statement.id).copied().unwrap_or_default(),
                statement.incoming_references
            );
        }
    }

    #[test]
    fn graph_filter_focus_vocabulary_and_table_fields_are_operational() {
        let input = rich_input();
        let spec = VizSpec {
            focus: Some(format!("{EX}alice")),
            vocabulary: vec![VizVocabularyMapping {
                prefix: "ex".to_owned(),
                namespace: EX.to_owned(),
            }],
            graph_policy: VizGraphPolicy::Include(vec![format!("{EX}facts")]),
            table_fields: vec![VizTableField::Statement, VizTableField::AssertedIn],
            ..VizSpec::default()
        };
        let projection = project_graph_input(&input, &spec).expect("project");
        assert_eq!(projection.assertions.len(), 2);
        assert_eq!(projection.relations, [] as [_; 0]);
        assert!(
            projection
                .graphs
                .iter()
                .all(|graph| graph.label == "ex:facts")
        );
        let alice = projection
            .terms
            .iter()
            .find(|term| term.label == "ex:alice")
            .expect("focused alice");
        assert!(alice.roles.contains(&VizRole::Focus));
        assert_eq!(
            projection.table.fields,
            vec![VizTableField::Statement, VizTableField::AssertedIn]
        );
    }

    #[test]
    fn generalized_literal_subject_is_explicit() {
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: TermValue::Literal {
                    lexical_form: "subject".to_owned(),
                    datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                    language: None,
                    direction: None,
                },
                predicate: KNOWS.to_owned(),
                object: iri("bob"),
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let projection = project_graph_input(&input, &VizSpec::default()).expect("project");
        assert_eq!(projection.statements[0].dialect, VizDialect::GeneralizedRdf);
        assert!(
            projection
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "viz-dialect-generalized-subject")
        );
    }

    /// A real selector matching both term kinds and a statement retains the
    /// separate original candidate lists after caller input/spec destruction.
    #[test]
    fn ambiguous_focus_retains_original_candidate_lists() {
        use purrdf_testkit::error_capture::{Capture, Event};
        use thin_rust_alloc_probe::CurrentThreadWindow;
        use thin_rust_error::ErrorValue;

        let mut input = rich_input();
        let statement = project_graph_input(&input, &VizSpec::default())
            .unwrap()
            .statements
            .into_iter()
            .next()
            .unwrap()
            .id;
        for object in [
            TermValue::Iri(statement.0.clone()),
            TermValue::Literal {
                lexical_form: statement.0.clone(),
                datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                language: None,
                direction: None,
            },
        ] {
            input.quads.push(VizInputQuad {
                subject: iri("selector"),
                predicate: KNOWS.to_owned(),
                object,
                graph_name: None,
            });
        }
        let mut terms = project_graph_input(&input, &VizSpec::default())
            .unwrap()
            .terms
            .into_iter()
            .filter_map(|term| {
                let value = match &term.value {
                    VizTermValue::Iri { value } => value,
                    VizTermValue::Literal { lexical_form, .. } => lexical_form,
                    VizTermValue::Blank { .. } => return None,
                };
                (value == &statement.0).then_some(term.id)
            })
            .collect::<Vec<_>>();
        terms.sort();
        assert_eq!(terms.len(), 2);
        let spec = VizSpec {
            focus: Some(statement.0.clone()),
            ..VizSpec::default()
        };
        let error = project_graph_input(&input, &spec).unwrap_err();
        drop(input);
        drop(spec);
        let native = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<VizFocusAmbiguity>()
            .unwrap();
        assert_eq!(native.term_matches, terms);
        assert_eq!(
            native.statement_matches.as_slice(),
            std::slice::from_ref(&statement)
        );
        let outer_events = Vec::with_capacity(16);
        let native_events = Vec::with_capacity(32);
        let window = CurrentThreadWindow::open();
        let outer = Capture::read_with_buffer(&error, outer_events);
        let ErrorValue::Cause(cause) = outer.field("cause") else {
            panic!("native ambiguity")
        };
        let cause = Capture::read_with_buffer(cause, native_events);
        let measured = window.close();
        assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
        assert_eq!(cause.code, "rdf-viz-focus-ambiguity");
        assert!(matches!(cause.events.as_slice(), [
            Event::Value(Some("focus"), ErrorValue::Text(focus)),
            Event::BeginList(Some("term_matches"), 2),
            Event::Value(None, ErrorValue::Text(first)),
            Event::Value(None, ErrorValue::Text(second)), Event::EndList,
            Event::BeginList(Some("statement_matches"), 1),
            Event::Value(None, ErrorValue::Text(found_statement)), Event::EndList,
        ] if *focus == statement.0.as_str() && *first == terms[0].0.as_str()
            && *second == terms[1].0.as_str() && *found_statement == statement.0.as_str()));
        assert_eq!(
            error.to_string(),
            format!("visualization focus {:?} is ambiguous", statement.0)
        );
    }

    /// Exercise the real registration-conflict guard with pre-existing native
    /// registry state; this is not a claim of finding an FNV collision.
    #[test]
    fn identity_registration_conflict_retains_original_operands() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_alloc_probe::CurrentThreadWindow;
        use thin_rust_error::ErrorValue;

        let (error, identity) = {
            let spec = VizSpec::default();
            let mut builder = ProjectionBuilder::new(&spec);
            let prefix = "term:é|scope".to_owned();
            let key = "incoming|\"β\"\n".to_owned();
            let id = builder.mint_id(&prefix, &key).unwrap();
            assert_eq!(builder.mint_id(&prefix, &key).unwrap(), id);
            assert_eq!(builder.identity_keys.len(), 1);
            builder
                .identity_keys
                .insert(id.clone(), "previous|\"α\"\n".to_owned());
            let error = builder.mint_id(&prefix, &key).unwrap_err();
            assert_eq!(
                builder.identity_keys.get(&id).map(String::as_str),
                Some("previous|\"α\"\n")
            );
            let neighbor = builder.mint_id(&prefix, "neighbor").unwrap();
            assert_ne!(neighbor, id);
            assert_eq!(
                builder.identity_keys.get(&neighbor).map(String::as_str),
                Some("neighbor")
            );
            (error, id)
        };
        let native = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<VizIdentityCollision>()
            .unwrap();
        assert_eq!(native.identity, identity);
        assert_eq!(native.prefix, "term:é|scope");
        assert_eq!(native.existing_key, "previous|\"α\"\n");
        assert_eq!(native.incoming_key, "incoming|\"β\"\n");
        let outer_events = Vec::with_capacity(16);
        let native_events = Vec::with_capacity(16);
        let window = CurrentThreadWindow::open();
        let outer = Capture::read_with_buffer(&error, outer_events);
        let ErrorValue::Cause(cause) = outer.field("cause") else {
            panic!("native conflict")
        };
        let cause = Capture::read_with_buffer(cause, native_events);
        let measured = window.close();
        assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
        assert_eq!(cause.code, "rdf-viz-identity-conflict");
        assert!(matches!(cause.field("identity"), ErrorValue::Text(value) if value == identity));
        assert!(matches!(
            cause.field("prefix"),
            ErrorValue::Text("term:é|scope")
        ));
        assert!(matches!(
            cause.field("existing_key"),
            ErrorValue::Text("previous|\"α\"\n")
        ));
        assert!(matches!(
            cause.field("incoming_key"),
            ErrorValue::Text("incoming|\"β\"\n")
        ));
        assert_eq!(
            error.to_string(),
            format!("visualization structural identity collision for {identity}")
        );
    }

    #[test]
    fn invalid_focus_and_duplicate_table_fields_hard_error() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_alloc_probe::CurrentThreadWindow;
        use thin_rust_error::ErrorValue;

        let expected_focus = format!("{EX}missing");
        let err = {
            let missing_focus = VizSpec {
                focus: Some(expected_focus.clone()),
                ..VizSpec::default()
            };
            project_graph_input(&rich_input(), &missing_focus).expect_err("missing focus")
        };
        assert!(matches!(err, VizError::UnknownFocus(_)));
        assert!(std::error::Error::source(&err).is_none());
        let events = Vec::with_capacity(8);
        let window = CurrentThreadWindow::open();
        let fields = Capture::read_with_buffer(&err, events);
        let measured = window.close();
        assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
        assert_eq!(fields.code, "rdf-viz-unknown-focus");
        assert!(
            matches!(fields.field("focus"), ErrorValue::Text(value) if value == expected_focus)
        );
        assert_eq!(
            err.to_string(),
            format!("visualization focus {expected_focus:?} does not match the projection")
        );

        let duplicate_fields = VizSpec {
            table_fields: vec![VizTableField::Statement, VizTableField::Statement],
            ..VizSpec::default()
        };
        let err =
            project_graph_input(&rich_input(), &duplicate_fields).expect_err("duplicate fields");
        assert!(matches!(err, VizError::InvalidSpec(_)));

        // Refusal owners outlive the input and spec. Competing later errors must
        // not replace the original vocabulary/selector/table validation order.
        let mapping = |prefix: &str, namespace: &str| VizVocabularyMapping {
            prefix: prefix.to_owned(),
            namespace: namespace.to_owned(),
        };
        let cases = [
            (
                VizSpec {
                    vocabulary: vec![mapping("a", "x"), mapping("", "y")],
                    graph_policy: VizGraphPolicy::Include(vec![String::new()]),
                    table_fields: duplicate_fields.table_fields.clone(),
                    ..VizSpec::default()
                },
                VizError::InvalidVocabulary(VizVocabularyError::EmptyMapping {
                    index: 1,
                    prefix: String::new(),
                    namespace: "y".to_owned(),
                }),
                "visualization vocabulary mappings require non-empty prefix and namespace",
            ),
            (
                VizSpec {
                    vocabulary: vec![
                        mapping("a", "x"),
                        mapping("b", "y"),
                        mapping("a", "x"),
                        mapping("a", "y"),
                    ],
                    ..VizSpec::default()
                },
                VizError::InvalidVocabulary(VizVocabularyError::PrefixConflict {
                    index: 3,
                    previous_index: 2,
                    prefix: "a".to_owned(),
                    existing_namespace: "x".to_owned(),
                    incoming_namespace: "y".to_owned(),
                }),
                "visualization prefix \"a\" maps to multiple namespaces",
            ),
            (
                VizSpec {
                    vocabulary: vec![mapping("a", "x"), mapping("a", "x"), mapping("b", "x")],
                    ..VizSpec::default()
                },
                VizError::InvalidVocabulary(VizVocabularyError::NamespaceConflict {
                    index: 2,
                    previous_index: 1,
                    namespace: "x".to_owned(),
                    existing_prefix: "a".to_owned(),
                    incoming_prefix: "b".to_owned(),
                }),
                "visualization namespace \"x\" maps to multiple prefixes",
            ),
            (
                VizSpec {
                    graph_policy: VizGraphPolicy::Include(vec![
                        "default".to_owned(),
                        String::new(),
                    ]),
                    table_fields: duplicate_fields.table_fields,
                    ..VizSpec::default()
                },
                VizError::InvalidSpec(VizSpecError::EmptyGraphSelector { index: 1 }),
                "visualization graph selectors must not be empty",
            ),
            (
                VizSpec {
                    table_fields: vec![
                        VizTableField::Depth,
                        VizTableField::Statement,
                        VizTableField::Depth,
                        VizTableField::Statement,
                    ],
                    ..VizSpec::default()
                },
                VizError::InvalidSpec(VizSpecError::DuplicateTableField {
                    field: VizTableField::Depth,
                    first_index: 0,
                    index: 2,
                    actual: 4,
                    unique: 2,
                }),
                "visualization table fields must be unique",
            ),
        ];
        for (spec, expected, message) in cases {
            let error = project_graph_input(&rich_input(), &spec).expect_err("native spec refusal");
            drop(spec);
            assert_eq!(error, expected);
            assert_eq!(error.to_string(), message);
            match &error {
                VizError::InvalidVocabulary(_) => {
                    assert!(
                        std::error::Error::source(&error)
                            .unwrap()
                            .is::<VizVocabularyError>()
                    );
                }
                VizError::InvalidSpec(_) => {
                    assert!(
                        std::error::Error::source(&error)
                            .unwrap()
                            .is::<VizSpecError>()
                    );
                }
                _ => panic!("vocabulary or specification cause"),
            }
            let outer_events = Vec::with_capacity(32);
            let events = Vec::with_capacity(32);
            let window = CurrentThreadWindow::open();
            let outer = Capture::read_with_buffer(&error, outer_events);
            let ErrorValue::Cause(native) = outer.field("cause") else {
                panic!("original native specification cause")
            };
            let fields = Capture::read_with_buffer(native, events);
            let measured = window.close();
            assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
            assert!(matches!(fields.field("index"), ErrorValue::Unsigned(_)));
        }

        // Repeated identical mappings, nonempty caller-selected lexical values,
        // and unique fields remain admitted.
        let spec = VizSpec {
            vocabulary: vec![mapping("a", "x"), mapping("a", "x"), mapping(" ", " ")],
            table_fields: vec![VizTableField::Depth, VizTableField::Statement],
            ..VizSpec::default()
        };
        assert!(project_graph_input(&rich_input(), &spec).is_ok());
    }

    #[test]
    fn size_limits_hard_error() {
        let spec = VizSpec {
            max_statements: 0,
            ..VizSpec::default()
        };
        let input = VizGraphInput {
            quads: vec![VizInputQuad {
                subject: iri("alice"),
                predicate: KNOWS.to_owned(),
                object: iri("bob"),
                graph_name: None,
            }],
            ..VizGraphInput::default()
        };
        let err = project_graph_input(&input, &spec).expect_err("too large");
        assert!(matches!(
            err,
            VizError::TooLarge {
                limit: "statements",
                actual: 1,
                allowed: 0,
            }
        ));

        let term_spec = VizSpec {
            max_terms: 0,
            ..VizSpec::default()
        };
        let mut builder = ProjectionBuilder::new(&term_spec);
        let err = builder.term_id(iri("alice")).expect_err("too many terms");
        assert!(matches!(
            err,
            VizError::TooLarge {
                limit: "terms",
                actual: 1,
                allowed: 0,
            }
        ));
        assert!(builder.terms.is_empty());
        assert!(builder.term_by_key.is_empty());
    }

    #[test]
    fn full_labels_are_rdf_lexical_terms() {
        let full = VizLabelPolicy::Full;
        assert_eq!(
            label_for_term(&iri("alice"), full, &PrefixMap::new()),
            "<https://example.org/alice>"
        );
        assert_eq!(
            label_for_term(
                &TermValue::Literal {
                    lexical_form: "a\"b\n".to_owned(),
                    datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                    language: None,
                    direction: None,
                },
                full,
                &PrefixMap::new(),
            ),
            "\"a\\\"b\\n\""
        );
        assert_eq!(
            label_for_term(
                &TermValue::Literal {
                    lexical_form: "مرحبا".to_owned(),
                    datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
                    language: Some("ar".to_owned()),
                    direction: Some(RdfTextDirection::Rtl),
                },
                full,
                &PrefixMap::new(),
            ),
            "\"مرحبا\"@ar--rtl"
        );
    }

    /// A compact literal label escapes its lexical form as a literal body, so a quote
    /// or a line break inside it cannot end the quoted text early; a plain lexical
    /// form is labelled byte for byte as before.
    #[test]
    fn compact_literal_labels_escape_the_lexical_form() {
        let literal = |lexical_form: &str| TermValue::Literal {
            lexical_form: lexical_form.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
            language: None,
            direction: None,
        };
        let compact = VizLabelPolicy::Compact;
        let prefixes = PrefixMap::new();
        assert_eq!(
            label_for_term(&literal("say \"hi\"\n\\"), compact, &prefixes),
            "\"say \\\"hi\\\"\\n\\\\\""
        );
        assert_eq!(
            label_for_term(&literal("plain text"), compact, &prefixes),
            "\"plain text\""
        );
    }

    /// Compact IRI labels use the longest matching vocabulary namespace, and fall back
    /// to the local name, or to the whole IRI when it ends in a delimiter.
    #[test]
    fn compact_iri_labels_use_the_longest_namespace_then_the_local_name() {
        let prefixes: PrefixMap = [("ex", EX), ("exv", "https://example.org/vocab/")]
            .into_iter()
            .collect();
        let compact = VizLabelPolicy::Compact;
        let label = |iri: &str| label_for_term(&TermValue::Iri(iri.to_owned()), compact, &prefixes);
        assert_eq!(label("https://example.org/vocab/knows"), "exv:knows");
        assert_eq!(label("https://example.org/alice"), "ex:alice");
        assert_eq!(label("https://other.example/ns#Thing"), "Thing");
        assert_eq!(
            label("https://other.example/ns/"),
            "https://other.example/ns/"
        );
    }

    #[test]
    fn the_full_label_triple_delimiters_are_the_term_syntax_ones() {
        assert_eq!(
            FULL_LABEL_TRIPLE_OPEN,
            format!("{} ", term_syntax::TRIPLE_TERM_OPEN)
        );
        assert_eq!(
            FULL_LABEL_TRIPLE_CLOSE,
            format!(" {}", term_syntax::TRIPLE_TERM_CLOSE)
        );
    }

    fn rich_input() -> VizGraphInput {
        VizGraphInput {
            quads: vec![
                VizInputQuad {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                    graph_name: Some(iri("facts")),
                },
                VizInputQuad {
                    subject: iri("bob"),
                    predicate: KNOWS.to_owned(),
                    object: iri("carol"),
                    graph_name: Some(iri("facts")),
                },
            ],
            reifiers: vec![VizInputReifier {
                reifier: iri("claim"),
                statement: VizInputStatement {
                    subject: iri("alice"),
                    predicate: KNOWS.to_owned(),
                    object: iri("bob"),
                },
                graph_name: Some(iri("claims")),
            }],
            annotations: vec![VizInputAnnotation {
                reifier: iri("claim"),
                predicate: ATTRIBUTED_TO.to_owned(),
                object: iri("carol"),
                graph_name: Some(iri("provenance")),
            }],
        }
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The term keys, the full labels and the statement references against their
    //! recursive references, and at a hundred thousand levels on a 128 KiB thread.

    use core::fmt::{self, Write as _};

    use purrdf_core::TermValue;

    use super::{
        ProjectionBuilder, VizError, VizSpec, VizValueRef, full_term_label, predicate_iri,
        term_key, write_json_string,
    };

    /// The recursive reference of [`term_key`].
    fn reference_key(value: &TermValue, out: &mut String) -> fmt::Result {
        match value {
            TermValue::Triple { s, p, o } => {
                out.write_str("triple(")?;
                reference_key(s, out)?;
                out.write_char('|')?;
                reference_key(p, out)?;
                out.write_char('|')?;
                reference_key(o, out)?;
                out.write_char(')')
            }
            TermValue::Iri(iri) => {
                out.write_str("iri:")?;
                write_json_string(iri, out);
                Ok(())
            }
            leaf => out.write_str(&term_key(leaf)),
        }
    }

    /// The recursive reference of [`full_term_label`].
    fn reference_label(value: &TermValue) -> String {
        match value {
            TermValue::Triple { s, p, o } => format!(
                "<<( {} {} {} )>>",
                reference_label(s),
                reference_label(p),
                reference_label(o)
            ),
            leaf => full_term_label(leaf),
        }
    }

    /// The recursive reference of [`ProjectionBuilder::value_ref`].
    fn reference_ref(
        builder: &mut ProjectionBuilder<'_>,
        value: TermValue,
    ) -> Result<VizValueRef, VizError> {
        match value {
            TermValue::Triple { s, p, o } => {
                let predicate = predicate_iri(p.into_inner())?;
                let subject_ref = reference_ref(builder, s.into_inner())?;
                let predicate_id = builder.predicate_id(predicate)?;
                let object_ref = reference_ref(builder, o.into_inner())?;
                Ok(VizValueRef::Statement {
                    id: builder.finish_statement(subject_ref, predicate_id, object_ref)?,
                })
            }
            other => Ok(VizValueRef::Term {
                id: builder.term_id(other)?,
            }),
        }
    }

    /// Everything a builder has recorded, spelled for comparison.
    fn recorded(builder: &ProjectionBuilder<'_>) -> String {
        format!(
            "{:?} {:?} {:?} {:?}",
            builder.terms, builder.statements, builder.references, builder.diagnostics
        )
    }

    /// The work-list keys, labels and references answer every generated term exactly as
    /// their recursive references do — the reference built, the statements minted and
    /// the refusal of a non-IRI predicate included.
    #[test]
    fn the_walks_agree_with_their_recursive_references_on_generated_terms() {
        let (mut nested, mut refused) = (0, 0);
        let spec = VizSpec::default();
        for seed in 0..400_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = purrdf_core::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                purrdf_core::term_fixture::TermShape::Any,
            );
            nested += usize::from(budget < 7);
            let mut expected_key = String::new();
            reference_key(&value, &mut expected_key).expect("a String accepts text");
            assert_eq!(term_key(&value), expected_key, "seed {seed}");
            assert_eq!(
                full_term_label(&value),
                reference_label(&value),
                "seed {seed}"
            );

            let (mut built, mut expected) =
                (ProjectionBuilder::new(&spec), ProjectionBuilder::new(&spec));
            let found = built.value_ref(value.clone());
            let reference = reference_ref(&mut expected, value);
            assert_eq!(
                format!("{found:?}"),
                format!("{reference:?}"),
                "seed {seed}"
            );
            assert_eq!(recorded(&built), recorded(&expected), "seed {seed}");
            refused += usize::from(found.is_err());
        }
        assert!(nested > 0, "some generated term nests a triple term in one");
        assert!(
            refused > 0,
            "some generated triple term has a non-IRI predicate"
        );
    }

    /// A triple term a hundred thousand levels deep is keyed, labelled and referenced —
    /// one statement minted a level — on a thread whose whole stack is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_term_is_walked_on_a_128_kib_thread() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let value = purrdf_core::term_fixture::triple_chain(LEVELS);
            assert_eq!(term_key(&value).matches("triple(").count(), LEVELS);
            assert_eq!(full_term_label(&value).matches("<<( ").count(), LEVELS);
            let spec = VizSpec {
                max_statements: 2 * LEVELS,
                max_terms: 6 * LEVELS,
                ..VizSpec::default()
            };
            let mut builder = ProjectionBuilder::new(&spec);
            let reference = builder.value_ref(value).expect("every predicate is an IRI");
            assert!(matches!(reference, VizValueRef::Statement { .. }));
            assert_eq!(builder.statements.len(), LEVELS);
        })
        .expect("the thread starts");
    }
}
