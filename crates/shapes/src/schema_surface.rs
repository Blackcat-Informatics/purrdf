// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic OWL/RDFS property-surface derivation for developer schemas.
//!
//! This is deliberately a bounded schema theory, not an instance reasoner. It
//! computes one sparse class/property relation with source-axiom provenance;
//! every schema emitter and both public coverage manifests project from that
//! relation.
//!
//! Anonymous OWL class expressions are part of the theory. A restriction
//! (`owl:someValuesFrom`, `owl:allValuesFrom`, `owl:hasValue`, `owl:hasSelf`
//! and the six cardinality forms) or a boolean form (`owl:unionOf`,
//! `owl:intersectionOf`, `owl:complementOf`, `owl:oneOf`) asserted of a named
//! class through `rdfs:subClassOf` or `owl:equivalentClass` is recorded with
//! its source axiom, inherited by every subclass, projected onto the class's
//! developer schema where a JSON Schema keyword carries it, and reported in the
//! class-expression manifest with its outcome either way. Only structurally
//! malformed input — a restriction without `owl:onProperty`, an ill-typed
//! cardinality, an ill-formed or cyclic RDF list, an expression that contains
//! itself — fails, with a typed error. A blank node carrying several readings
//! (several facets or values on one restriction, several constructs) is their
//! conjunction.
//!
//! Expression nesting retains the shared `MAX_OWL_EXPRESSION_DEPTH` guard.
//! Class width, list membership, fact closure and coverage dimensions are
//! derived from the current input. The existing expression-expansion guard
//! bounds exponentially repeated anonymous subtrees; caching charges the same
//! original occurrences and retains their original depth before copying.
//! RDF lists are read by the strict iterative walker.

use std::collections::{BTreeMap, BTreeSet};

use ::purrdf_rdf::RdfDataset;
use purrdf_xsd::XsdDatatype;

use crate::data::{GraphFilter, native_quads, objects_of};
use crate::json_schema::{
    MAX_OWL_EXPRESSION_DEPTH, MAX_OWL_EXPRESSION_NODES, SchemaClassExpressionAxiom,
    SchemaClassExpressionCoverage, SchemaClassExpressionReport, SchemaClassPropertyCoverage,
    SchemaCompileError, SchemaCompileRequest, SchemaCoverageClass, SchemaCoverageDecision,
    SchemaCoveragePrecision, SchemaCoverageProvenance, SchemaCoverageReport, SchemaCoverageStatus,
    SchemaExpressionComponent, SchemaExpressionOutcome, SchemaPropertyCoverage, SchemaProvenanceId,
    SchemaSparseClassCoverage, SchemaSparseCoverageReport, SchemaSparsePropertyCoverage,
    SchemaSurfaceMode,
};
use crate::model::{rdf, rdfs};
use crate::shapes::{ClosedMode, Constraint, Path, Shape, Target};
use crate::term::{NamedNode, Term};

use purrdf_iri::vocab::owl::{
    ALL_DISJOINT_CLASSES as OWL_ALL_DISJOINT_CLASSES, DISJOINT_UNION_OF as OWL_DISJOINT_UNION_OF,
    DISJOINT_WITH as OWL_DISJOINT_WITH, HAS_KEY as OWL_HAS_KEY, MEMBERS as OWL_MEMBERS,
    NOTHING as OWL_NOTHING, NS as OWL_NS, SYMMETRIC_PROPERTY as OWL_SYMMETRIC_PROPERTY,
    THING as OWL_THING,
};
use purrdf_iri::vocab::owl::{
    ALL_VALUES_FROM as OWL_ALL_VALUES_FROM, ANNOTATION_PROPERTY as OWL_ANNOTATION_PROPERTY,
    CARDINALITY as OWL_CARDINALITY, CLASS as OWL_CLASS, COMPLEMENT_OF as OWL_COMPLEMENT_OF,
    DATA_RANGE as OWL_DATA_RANGE, DATATYPE_COMPLEMENT_OF as OWL_DATATYPE_COMPLEMENT_OF,
    DATATYPE_PROPERTY as OWL_DATATYPE_PROPERTY, EQUIVALENT_CLASS as OWL_EQUIVALENT_CLASS,
    EQUIVALENT_PROPERTY as OWL_EQUIVALENT_PROPERTY, FUNCTIONAL_PROPERTY as OWL_FUNCTIONAL_PROPERTY,
    HAS_SELF as OWL_HAS_SELF, HAS_VALUE as OWL_HAS_VALUE, INTERSECTION_OF as OWL_INTERSECTION_OF,
    INVERSE_FUNCTIONAL_PROPERTY as OWL_INVERSE_FUNCTIONAL_PROPERTY, INVERSE_OF as OWL_INVERSE_OF,
    MAX_CARDINALITY as OWL_MAX_CARDINALITY,
    MAX_QUALIFIED_CARDINALITY as OWL_MAX_QUALIFIED_CARDINALITY,
    MIN_CARDINALITY as OWL_MIN_CARDINALITY,
    MIN_QUALIFIED_CARDINALITY as OWL_MIN_QUALIFIED_CARDINALITY,
    OBJECT_PROPERTY as OWL_OBJECT_PROPERTY, ON_CLASS as OWL_ON_CLASS,
    ON_DATA_RANGE as OWL_ON_DATA_RANGE, ON_DATATYPE as OWL_ON_DATATYPE,
    ON_PROPERTIES as OWL_ON_PROPERTIES, ON_PROPERTY as OWL_ON_PROPERTY, ONE_OF as OWL_ONE_OF,
    QUALIFIED_CARDINALITY as OWL_QUALIFIED_CARDINALITY, SOME_VALUES_FROM as OWL_SOME_VALUES_FROM,
    UNION_OF as OWL_UNION_OF, WITH_RESTRICTIONS as OWL_WITH_RESTRICTIONS,
};
use purrdf_iri::vocab::rdf::{
    DIR_LANG_STRING as RDF_DIR_LANG_STRING, HTML as RDF_HTML, JSON as RDF_JSON,
    LANG_STRING as RDF_LANG_STRING, PLAIN_LITERAL as RDF_PLAIN_LITERAL, PROPERTY as RDF_PROPERTY,
    XML_LITERAL as RDF_XML_LITERAL,
};
use purrdf_iri::vocab::rdfs::{
    DATATYPE as RDFS_DATATYPE, DOMAIN as RDFS_DOMAIN, LITERAL as RDFS_LITERAL,
    SUB_PROPERTY_OF as RDFS_SUB_PROPERTY_OF,
};
use purrdf_xsd::datatype::{
    OWL_RATIONAL, OWL_REAL, XSD_BOOLEAN, XSD_LENGTH, XSD_MAX_EXCLUSIVE, XSD_MAX_INCLUSIVE,
    XSD_MAX_LENGTH, XSD_MIN_EXCLUSIVE, XSD_MIN_INCLUSIVE, XSD_MIN_LENGTH, XSD_PATTERN,
};

// ── Expression model ────────────────────────────────────────────────────────

/// The canonical rendering of an anonymous individual inside an expression.
/// A blank-node label is local to one parse, so it never enters a canonical
/// rendering: the expression would otherwise change with triple order.
const ANONYMOUS_INDIVIDUAL: &str = "[]";

/// An RDF term inside an expression — an `owl:oneOf` member, an `owl:hasValue`
/// filler or a facet value — ordered by its canonical rendering.
#[derive(Debug, Clone)]
pub(crate) struct ExpressionTerm {
    key: String,
    pub(crate) term: Term,
}

impl ExpressionTerm {
    fn new(term: Term) -> Self {
        let key = match &term {
            Term::BlankNode(_) => ANONYMOUS_INDIVIDUAL.to_owned(),
            _ => term.to_string(),
        };
        Self { key, term }
    }

    /// Whether the term is an anonymous individual (a blank node), which has
    /// no `@id` stable beyond one document.
    pub(crate) const fn is_anonymous(&self) -> bool {
        matches!(self.term, Term::BlankNode(_))
    }

    /// Whether the term is a named individual.
    pub(crate) const fn is_named(&self) -> bool {
        matches!(self.term, Term::NamedNode(_))
    }

    /// Whether the term is a literal.
    pub(crate) const fn is_literal(&self) -> bool {
        matches!(self.term, Term::Literal(_))
    }
}

impl PartialEq for ExpressionTerm {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for ExpressionTerm {}

impl PartialOrd for ExpressionTerm {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExpressionTerm {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

/// An OWL object or data property expression: a named property, or the
/// inverse of one (`[ owl:inverseOf p ]`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PropertyExpression {
    Named(String),
    Inverse(String),
}

impl PropertyExpression {
    fn iri(&self) -> &str {
        match self {
            Self::Named(iri) | Self::Inverse(iri) => iri,
        }
    }

    const fn is_inverse(&self) -> bool {
        matches!(self, Self::Inverse(_))
    }

    fn write_canonical(&self, out: &mut String) {
        match self {
            Self::Named(iri) => write_iri(out, iri),
            Self::Inverse(iri) => {
                out.push_str("inverse(");
                write_iri(out, iri);
                out.push(')');
            }
        }
    }

    fn canonical(&self) -> String {
        let mut out = String::new();
        self.write_canonical(&mut out);
        out
    }

    /// The provenance subject for an axiom whose subject is this expression:
    /// the bare IRI of a named property, the canonical rendering otherwise.
    fn provenance_subject(&self) -> String {
        match self {
            Self::Named(iri) => iri.clone(),
            Self::Inverse(_) => self.canonical(),
        }
    }
}

/// The property a restriction constrains: one property expression
/// (`owl:onProperty`), or several data properties (`owl:onProperties`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RestrictedProperty {
    One(PropertyExpression),
    Many(Vec<String>),
}

impl RestrictedProperty {
    fn write_canonical(&self, out: &mut String) {
        match self {
            Self::One(property) => property.write_canonical(out),
            Self::Many(properties) => {
                out.push_str("properties(");
                for (index, iri) in properties.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_iri(out, iri);
                }
                out.push(')');
            }
        }
    }

    fn canonical(&self) -> String {
        let mut out = String::new();
        self.write_canonical(&mut out);
        out
    }

    fn iris(&self) -> Vec<&str> {
        match self {
            Self::One(property) => vec![property.iri()],
            Self::Many(properties) => properties.iter().map(String::as_str).collect(),
        }
    }

    /// The named property this restriction constrains directly, when it is
    /// one named property (not an inverse, not several).
    pub(crate) fn named(&self) -> Option<&str> {
        match self {
            Self::One(PropertyExpression::Named(iri)) => Some(iri),
            _ => None,
        }
    }
}

/// The constraint of one OWL property restriction.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Restriction {
    /// `owl:someValuesFrom`: some value is in the filler.
    SomeValues(OntologyExpression),
    /// `owl:allValuesFrom`: every value is in the filler.
    AllValues(OntologyExpression),
    /// `owl:hasValue`: the term is a value.
    HasValue(ExpressionTerm),
    /// `owl:hasSelf true`: the focus node is its own value.
    HasSelf,
    /// `owl:minCardinality` / `owl:minQualifiedCardinality`.
    Min(u64, Option<OntologyExpression>),
    /// `owl:maxCardinality` / `owl:maxQualifiedCardinality`.
    Max(u64, Option<OntologyExpression>),
    /// `owl:cardinality` / `owl:qualifiedCardinality`.
    Exact(u64, Option<OntologyExpression>),
}

impl Restriction {
    /// The bytes a clone of the restriction holds, counting every node and
    /// string.
    pub(crate) fn clone_bytes(&self) -> usize {
        let mut pending = vec![ExpressionNode::Restriction(self)];
        expression_bytes(&mut pending)
    }

    /// Whether every instance of a class carrying the restriction has at least
    /// one value of the property.
    pub(crate) const fn is_existential(&self) -> bool {
        match self {
            Self::SomeValues(_) | Self::HasValue(_) | Self::HasSelf => true,
            Self::Min(count, _) | Self::Exact(count, _) => *count > 0,
            Self::AllValues(_) | Self::Max(..) => false,
        }
    }

    pub(crate) fn fillers(&self) -> impl Iterator<Item = &OntologyExpression> {
        match self {
            Self::SomeValues(filler) | Self::AllValues(filler) => Some(filler),
            Self::Min(_, qualifier) | Self::Max(_, qualifier) | Self::Exact(_, qualifier) => {
                qualifier.as_ref()
            }
            Self::HasValue(_) | Self::HasSelf => None,
        }
        .into_iter()
    }

    fn write_canonical(&self, on: &RestrictedProperty, out: &mut String) {
        let (name, count, filler) = match self {
            Self::SomeValues(filler) => ("some", None, Some(filler)),
            Self::AllValues(filler) => ("all", None, Some(filler)),
            Self::HasValue(term) => {
                out.push_str("has_value(");
                on.write_canonical(out);
                out.push(',');
                out.push_str(&term.key);
                out.push(')');
                return;
            }
            Self::HasSelf => ("has_self", None, None),
            Self::Min(count, qualifier) => ("min", Some(*count), qualifier.as_ref()),
            Self::Max(count, qualifier) => ("max", Some(*count), qualifier.as_ref()),
            Self::Exact(count, qualifier) => ("exact", Some(*count), qualifier.as_ref()),
        };
        out.push_str(name);
        out.push('(');
        if let Some(count) = count {
            out.push_str(&count.to_string());
            out.push(',');
        }
        on.write_canonical(out);
        if let Some(filler) = filler {
            out.push(',');
            filler.write_canonical(out);
        }
        out.push(')');
    }
}

/// An OWL 2 class expression or data range, as the bounded schema theory reads
/// it (OWL 2 Mapping to RDF Graphs, Tables 12 and 13).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OntologyExpression {
    Named(String),
    Union(Vec<Self>),
    Intersection(Vec<Self>),
    /// `owl:complementOf`.
    Complement(Box<Self>),
    /// `owl:oneOf`: named or anonymous individuals, or literals.
    OneOf(Vec<ExpressionTerm>),
    /// An `owl:Restriction`.
    Restriction(RestrictedProperty, Box<Restriction>),
    /// `owl:onDatatype` with `owl:withRestrictions` facet/value pairs.
    DatatypeRestriction(String, Vec<(String, ExpressionTerm)>),
    /// `owl:datatypeComplementOf`.
    DatatypeComplement(Box<Self>),
}

/// A node of an expression tree not yet counted by [`expression_bytes`].
enum ExpressionNode<'a> {
    Expression(&'a OntologyExpression),
    Restriction(&'a Restriction),
}

/// The bytes the nodes pending, and every node below them, hold: each node,
/// its strings and its terms. A walk over a work list, so no depth of
/// expression spends a stack frame.
fn expression_bytes(pending: &mut Vec<ExpressionNode<'_>>) -> usize {
    let term_bytes = |term: &ExpressionTerm| {
        size_of::<ExpressionTerm>().saturating_add(term.key.len().saturating_mul(2))
    };
    let mut total = 0_usize;
    while let Some(node) = pending.pop() {
        match node {
            ExpressionNode::Expression(expression) => {
                total = total.saturating_add(size_of::<OntologyExpression>());
                match expression {
                    OntologyExpression::Named(iri) => total = total.saturating_add(iri.len()),
                    OntologyExpression::Union(members)
                    | OntologyExpression::Intersection(members) => {
                        pending.extend(members.iter().map(ExpressionNode::Expression));
                    }
                    OntologyExpression::Complement(inner)
                    | OntologyExpression::DatatypeComplement(inner) => {
                        pending.push(ExpressionNode::Expression(inner));
                    }
                    OntologyExpression::OneOf(members) => {
                        total = members
                            .iter()
                            .fold(total, |sum, term| sum.saturating_add(term_bytes(term)));
                    }
                    OntologyExpression::Restriction(on, restriction) => {
                        total = total.saturating_add(match on {
                            RestrictedProperty::One(
                                PropertyExpression::Named(iri) | PropertyExpression::Inverse(iri),
                            ) => iri.len(),
                            RestrictedProperty::Many(iris) => {
                                iris.iter().fold(0_usize, |sum, iri| {
                                    sum.saturating_add(size_of::<String>() + iri.len())
                                })
                            }
                        });
                        pending.push(ExpressionNode::Restriction(restriction));
                    }
                    OntologyExpression::DatatypeRestriction(base, facets) => {
                        total = facets.iter().fold(
                            total.saturating_add(base.len()),
                            |sum, (facet, term)| {
                                sum.saturating_add(
                                    size_of::<String>() + facet.len() + term_bytes(term),
                                )
                            },
                        );
                    }
                }
            }
            ExpressionNode::Restriction(restriction) => {
                total = total.saturating_add(size_of::<Restriction>());
                match restriction {
                    Restriction::SomeValues(filler) | Restriction::AllValues(filler) => {
                        pending.push(ExpressionNode::Expression(filler));
                    }
                    Restriction::HasValue(term) => total = total.saturating_add(term_bytes(term)),
                    Restriction::HasSelf => {}
                    Restriction::Min(_, qualifier)
                    | Restriction::Max(_, qualifier)
                    | Restriction::Exact(_, qualifier) => {
                        pending.extend(qualifier.iter().map(ExpressionNode::Expression));
                    }
                }
            }
        }
    }
    total
}

impl OntologyExpression {
    /// The bytes a clone of the expression holds, counting every node and
    /// string.
    pub(crate) fn clone_bytes(&self) -> usize {
        let mut pending = vec![ExpressionNode::Expression(self)];
        expression_bytes(&mut pending)
    }

    /// Whether the expression's extension is empty by its form: `owl:Nothing`,
    /// the empty enumeration, the complement of `owl:Thing`, a union of empty
    /// members, or an intersection with one.
    pub(crate) fn is_nothing(&self) -> bool {
        match self {
            Self::Named(iri) => iri == OWL_NOTHING,
            Self::OneOf(members) => members.is_empty(),
            Self::Complement(inner) => inner.is_thing(),
            Self::Union(members) => !members.is_empty() && members.iter().all(Self::is_nothing),
            Self::Intersection(members) => members.iter().any(Self::is_nothing),
            _ => false,
        }
    }

    /// Whether the expression is `owl:Thing` by its form: `owl:Thing` or the
    /// complement of an empty expression, or a restriction every individual
    /// meets: a minimum of zero, a universal over `owl:Thing`, or a maximum
    /// (or an exact count of zero) over an empty qualifier.
    pub(crate) fn is_thing(&self) -> bool {
        match self {
            Self::Named(iri) => iri == OWL_THING,
            Self::Complement(inner) => inner.is_nothing(),
            Self::Restriction(_, restriction) => match restriction.as_ref() {
                Restriction::Min(0, _) => true,
                Restriction::AllValues(filler) => filler.is_thing(),
                Restriction::Max(_, Some(qualifier)) | Restriction::Exact(0, Some(qualifier)) => {
                    qualifier.is_nothing()
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether no literal is in the expression's extension by its form alone:
    /// `¬rdfs:Literal`, an empty expression, or an intersection with such a
    /// member.
    fn excludes_literals_by_form(&self) -> bool {
        match self {
            Self::Complement(inner) => {
                matches!(&**inner, Self::Named(iri) if iri == RDFS_LITERAL)
            }
            Self::Intersection(members) => members.iter().any(Self::excludes_literals_by_form),
            Self::Union(members) => {
                !members.is_empty() && members.iter().all(Self::excludes_literals_by_form)
            }
            _ => self.is_nothing(),
        }
    }

    /// Whether no literal is in the expression's extension, given the named
    /// classes `literal_disjoint` known to hold none.
    pub(crate) fn excludes_literals(&self, literal_disjoint: &BTreeSet<String>) -> bool {
        match self {
            Self::Named(iri) => literal_disjoint.contains(iri) || iri == OWL_NOTHING,
            Self::Intersection(members) => members
                .iter()
                .any(|member| member.excludes_literals(literal_disjoint)),
            Self::Union(members) => {
                !members.is_empty()
                    && members
                        .iter()
                        .all(|member| member.excludes_literals(literal_disjoint))
            }
            _ => self.excludes_literals_by_form(),
        }
    }

    pub(crate) fn canonical(&self) -> String {
        let mut out = String::new();
        self.write_canonical(&mut out);
        out
    }

    fn write_canonical(&self, out: &mut String) {
        match self {
            Self::Named(iri) => write_iri(out, iri),
            Self::Union(members) => write_members(out, "union", members),
            Self::Intersection(members) => write_members(out, "intersection", members),
            Self::Complement(inner) => {
                out.push_str("complement(");
                inner.write_canonical(out);
                out.push(')');
            }
            Self::OneOf(members) => {
                out.push_str("one_of(");
                for (index, member) in members.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&member.key);
                }
                out.push(')');
            }
            Self::Restriction(on, restriction) => restriction.write_canonical(on, out),
            Self::DatatypeRestriction(base, facets) => {
                out.push_str("datatype_restriction(");
                write_iri(out, base);
                for (facet, value) in facets {
                    out.push(',');
                    write_iri(out, facet);
                    out.push('=');
                    out.push_str(&value.key);
                }
                out.push(')');
            }
            Self::DatatypeComplement(inner) => {
                out.push_str("datatype_complement(");
                inner.write_canonical(out);
                out.push(')');
            }
        }
    }

    /// The provenance subject for an axiom whose subject is this expression:
    /// the bare IRI of a named class, the canonical rendering otherwise.
    fn provenance_subject(&self) -> String {
        match self {
            Self::Named(iri) => iri.clone(),
            _ => self.canonical(),
        }
    }

    /// The named classes and datatypes of the expression's boolean skeleton:
    /// its named members through unions, intersections and complements, and a
    /// datatype restriction's base. Restriction fillers and enumerated
    /// individuals are not members.
    fn named_members(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Named(iri) | Self::DatatypeRestriction(iri, _) => {
                out.insert(iri.clone());
            }
            Self::Union(members) | Self::Intersection(members) => {
                for member in members {
                    member.named_members(out);
                }
            }
            Self::Complement(inner) | Self::DatatypeComplement(inner) => inner.named_members(out),
            Self::OneOf(_) | Self::Restriction(..) => {}
        }
    }

    /// Every IRI the expression names in a position a class may hold,
    /// restriction fillers and qualifiers included. A datatype restriction's
    /// base and a datatype complement's operand are datatypes by construction,
    /// so neither is named here.
    fn mentioned_names(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Named(iri) => {
                out.insert(iri.clone());
            }
            Self::Union(members) | Self::Intersection(members) => {
                for member in members {
                    member.mentioned_names(out);
                }
            }
            Self::Complement(inner) => inner.mentioned_names(out),
            Self::Restriction(_, restriction) => {
                for filler in restriction.fillers() {
                    filler.mentioned_names(out);
                }
            }
            Self::OneOf(_) | Self::DatatypeRestriction(..) | Self::DatatypeComplement(_) => {}
        }
    }

    /// Visit every restriction the expression contains, at any depth.
    fn visit_restrictions<'s, E>(
        &'s self,
        visit: &mut impl FnMut(&'s RestrictedProperty, &'s Restriction) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Named(_) | Self::OneOf(_) | Self::DatatypeRestriction(..) => Ok(()),
            Self::Union(members) | Self::Intersection(members) => {
                for member in members {
                    member.visit_restrictions(visit)?;
                }
                Ok(())
            }
            Self::Complement(inner) | Self::DatatypeComplement(inner) => {
                inner.visit_restrictions(visit)
            }
            Self::Restriction(on, restriction) => {
                visit(on, restriction)?;
                for filler in restriction.fillers() {
                    filler.visit_restrictions(visit)?;
                }
                Ok(())
            }
        }
    }

    /// Whether the boolean skeleton holds a construct only a class expression
    /// has: a restriction, a complement, or an enumeration of individuals.
    fn has_class_only_construct(&self) -> bool {
        match self {
            Self::Restriction(..) | Self::Complement(_) => true,
            Self::OneOf(members) => members.iter().any(|member| !member.is_literal()),
            Self::Union(members) | Self::Intersection(members) => {
                members.iter().any(Self::has_class_only_construct)
            }
            Self::Named(_) | Self::DatatypeRestriction(..) | Self::DatatypeComplement(_) => false,
        }
    }

    /// Whether the boolean skeleton holds a construct only a data range has: a
    /// datatype restriction, a datatype complement, or an enumeration of
    /// literals.
    fn has_data_only_construct(&self) -> bool {
        match self {
            Self::DatatypeRestriction(..) | Self::DatatypeComplement(_) => true,
            Self::OneOf(members) => members.iter().any(ExpressionTerm::is_literal),
            Self::Union(members) | Self::Intersection(members) => {
                members.iter().any(Self::has_data_only_construct)
            }
            Self::Complement(inner) => inner.has_data_only_construct(),
            Self::Named(_) | Self::Restriction(..) => false,
        }
    }

    /// Whether the expression is only named classes under unions and
    /// intersections — the fragment whose class membership the named
    /// hierarchy decides.
    fn is_named_skeleton(&self) -> bool {
        match self {
            Self::Named(_) => true,
            Self::Union(members) | Self::Intersection(members) => {
                members.iter().all(Self::is_named_skeleton)
            }
            _ => false,
        }
    }

    fn matches_class(
        &self,
        supertypes: &BTreeSet<String>,
        anonymous: &AnonymousSupers<'_>,
    ) -> bool {
        match self {
            Self::Named(iri) => iri == OWL_THING || supertypes.contains(iri),
            Self::Union(members) => {
                members
                    .iter()
                    .any(|member| member.matches_class(supertypes, anonymous))
                    || anonymous.entails_union(members)
            }
            Self::Intersection(members) => members
                .iter()
                .all(|member| member.matches_class(supertypes, anonymous)),
            _ => anonymous.entails(self),
        }
    }

    fn all_named_members_match(&self, predicate: &impl Fn(&str) -> bool) -> bool {
        match self {
            Self::Named(iri) | Self::DatatypeRestriction(iri, _) => predicate(iri),
            Self::Union(members) | Self::Intersection(members) => members
                .iter()
                .all(|member| member.all_named_members_match(predicate)),
            Self::Complement(inner) | Self::DatatypeComplement(inner) => {
                inner.all_named_members_match(predicate)
            }
            Self::OneOf(_) | Self::Restriction(..) => true,
        }
    }

    /// Replace each restriction on `inverse(p)` whose inverse is named by a
    /// restriction on that named property.
    fn resolve_inverses(&mut self, inverses: &BTreeMap<String, String>) {
        match self {
            Self::Named(_) | Self::OneOf(_) | Self::DatatypeRestriction(..) => {}
            Self::Union(members) | Self::Intersection(members) => {
                for member in members.iter_mut() {
                    member.resolve_inverses(inverses);
                }
                members.sort();
                members.dedup();
            }
            Self::Complement(inner) | Self::DatatypeComplement(inner) => {
                inner.resolve_inverses(inverses);
            }
            Self::Restriction(on, restriction) => {
                if let RestrictedProperty::One(PropertyExpression::Inverse(iri)) = on
                    && let Some(named) = inverses.get(iri.as_str())
                {
                    *on = RestrictedProperty::One(PropertyExpression::Named(named.clone()));
                }
                match restriction.as_mut() {
                    Restriction::SomeValues(filler) | Restriction::AllValues(filler) => {
                        filler.resolve_inverses(inverses);
                    }
                    Restriction::Min(_, Some(filler))
                    | Restriction::Max(_, Some(filler))
                    | Restriction::Exact(_, Some(filler)) => filler.resolve_inverses(inverses),
                    _ => {}
                }
            }
        }
    }

    /// The named properties restricted on the focus node itself: by a
    /// restriction, or a member of a union or intersection of them — not
    /// inside a complement, and not in a filler, which describes a value.
    fn focus_restricted<'s>(&'s self, out: &mut BTreeSet<&'s str>) {
        match self {
            Self::Restriction(on, _) => {
                if let Some(iri) = on.named() {
                    out.insert(iri);
                }
            }
            Self::Union(members) | Self::Intersection(members) => {
                for member in members {
                    member.focus_restricted(out);
                }
            }
            _ => {}
        }
    }

    /// The conjuncts of the expression: its members through nested
    /// intersections, the expression itself otherwise.
    fn conjuncts(&self) -> Vec<&Self> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(expression) = stack.pop() {
            if let Self::Intersection(members) = expression {
                stack.extend(members.iter().rev());
            } else {
                out.push(expression);
            }
        }
        out
    }
}

fn write_iri(out: &mut String, iri: &str) {
    out.push('<');
    out.push_str(iri);
    out.push('>');
}

fn write_members(out: &mut String, name: &str, members: &[OntologyExpression]) {
    out.push_str(name);
    out.push('(');
    for (index, member) in members.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        member.write_canonical(out);
    }
    out.push(')');
}

/// How exactly a developer schema states membership of one value in an
/// expression used as a filler or range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ValuePrecision {
    /// The value schema admits exactly the expression's values.
    Exact,
    /// The value schema judges every literal exactly but one typed
    /// `owl:rational`, which a real-number datatype's value space may hold
    /// and which it admits unjudged: exact over every other literal, so a
    /// maximum counted over it never rejects a conforming value.
    Judged,
    /// A named class: the value is an open node reference, as an
    /// `rdfs:range` class projects.
    ClassLike,
    /// The value schema admits more than the expression's values.
    Approximate,
}

/// The datatypes one compilation knows: every declared or defined one, and
/// each defined one's defining data range.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DatatypeScope<'d> {
    pub(crate) names: &'d BTreeSet<String>,
    pub(crate) definitions: &'d BTreeMap<String, OntologyExpression>,
}

/// What an `owl:withRestrictions` facet list over `base` restricts once a
/// defined base is expanded through its definition. OWL 2 Structural
/// Specification §9.4 gives a defined datatype no facets and no literals of its
/// own, but makes it a synonym of its defining range: a facet over it is read
/// as a facet over that range, the only values it can have.
pub(crate) enum DefinedBase<'d> {
    /// The base has no definition.
    Plain,
    /// The base is defined by a datatype, or by a restriction of one: the
    /// facets restrict that datatype, conjoined with the definition's own.
    Expanded(String, Vec<(String, ExpressionTerm)>),
    /// The base is defined by a data range facets cannot restrict (a union,
    /// an enumeration, a complement), or its definitions cycle.
    Opaque(Option<&'d OntologyExpression>),
}

/// Expand `base[facets]` through the base's definition, following a chain
/// of defined datatypes to the first that is not defined.
pub(crate) fn expand_defined_base<'d>(
    base: &str,
    facets: &[(String, ExpressionTerm)],
    definitions: &'d BTreeMap<String, OntologyExpression>,
) -> DefinedBase<'d> {
    let Some(mut definition) = definitions.get(base) else {
        return DefinedBase::Plain;
    };
    let mut conjoined: Vec<(String, ExpressionTerm)> = facets.to_vec();
    // Each step names a further definition, so a chain longer than there are
    // definitions is a cycle.
    for _ in 0..=definitions.len() {
        let next = match definition {
            OntologyExpression::Named(iri) => iri,
            OntologyExpression::DatatypeRestriction(iri, own) => {
                conjoined.splice(0..0, own.iter().cloned());
                iri
            }
            other => return DefinedBase::Opaque(Some(other)),
        };
        match definitions.get(next) {
            Some(further) => definition = further,
            None => return DefinedBase::Expanded(next.clone(), conjoined),
        }
    }
    DefinedBase::Opaque(None)
}

/// The precision of the value schema an expression projects as.
pub(crate) fn value_precision(
    expression: &OntologyExpression,
    datatypes: DatatypeScope<'_>,
) -> ValuePrecision {
    precision_within(expression, datatypes, datatypes.definitions.len())
}

/// [`value_precision`], expanding at most `expansions` more definitions: a
/// definition reached through itself is not expanded again, as the schema
/// compiler does not expand it again.
fn precision_within(
    expression: &OntologyExpression,
    datatypes: DatatypeScope<'_>,
    expansions: usize,
) -> ValuePrecision {
    match expression {
        OntologyExpression::Named(iri) => {
            if matches!(
                iri.as_str(),
                OWL_REAL | OWL_RATIONAL | RDF_JSON | RDF_XML_LITERAL | RDF_HTML
            ) {
                // Projected as literals of the datatype or its members without
                // judging the lexical form.
                ValuePrecision::Approximate
            } else if let Some(definition) = datatypes.definitions.get(iri) {
                // A defined datatype admits a literal typed with it by name, or
                // a value that meets its definition, so it is as exact as its
                // definition's schema.
                expansions
                    .checked_sub(1)
                    .map_or(ValuePrecision::Exact, |rest| {
                        precision_within(definition, datatypes, rest)
                    })
            } else if iri == OWL_THING || iri == OWL_NOTHING {
                ValuePrecision::Exact
            } else if is_datatype(iri, datatypes.names) {
                // Read by its value space, a real-number datatype also admits
                // every literal typed `owl:rational`, whose value no pattern
                // judges.
                if crate::owl_value_space::value_space(iri)
                    .is_some_and(|space| space.unjudged_rationals)
                {
                    ValuePrecision::Judged
                } else {
                    ValuePrecision::Exact
                }
            } else {
                ValuePrecision::ClassLike
            }
        }
        OntologyExpression::Union(members) | OntologyExpression::Intersection(members) => members
            .iter()
            .map(|member| precision_within(member, datatypes, expansions))
            .max()
            .unwrap_or(ValuePrecision::Exact),
        OntologyExpression::OneOf(members) => {
            // A literal member is matched by value: exactly for strings,
            // booleans, IEEE numbers and language-tagged strings; with every
            // `owl:rational` literal admitted for a real number; and by any
            // literal of its datatype otherwise.
            members
                .iter()
                .map(|member| match &member.term {
                    Term::Literal(literal)
                        if literal.language().is_some()
                            || crate::owl_value_space::equality_is_exact(
                                literal.datatype_str(),
                            ) =>
                    {
                        ValuePrecision::Exact
                    }
                    Term::Literal(literal)
                        if crate::owl_value_space::is_numeric(literal.datatype_str()) =>
                    {
                        ValuePrecision::Judged
                    }
                    _ => ValuePrecision::Approximate,
                })
                .max()
                .unwrap_or(ValuePrecision::Exact)
        }
        OntologyExpression::DatatypeRestriction(base, facets) => {
            if !is_datatype(base, datatypes.names) {
                return ValuePrecision::Approximate;
            }
            match expand_defined_base(base, facets, datatypes.definitions) {
                DefinedBase::Plain => {
                    let space = crate::owl_value_space::value_space(base);
                    if !facets
                        .iter()
                        .all(|(facet, value)| facet_supported(base, facet, &value.term))
                    {
                        ValuePrecision::Approximate
                    } else if space.is_some_and(|space| space.unjudged_rationals) {
                        ValuePrecision::Judged
                    } else {
                        ValuePrecision::Exact
                    }
                }
                DefinedBase::Expanded(base, facets) => precision_within(
                    &OntologyExpression::DatatypeRestriction(base, facets),
                    datatypes,
                    expansions,
                ),
                DefinedBase::Opaque(_) => ValuePrecision::Approximate,
            }
        }
        // A datatype complement is judged on the literal's datatype tag, not on
        // its value space: `"-3"^^xsd:integer` is a negative integer although
        // it is not tagged `xsd:negativeInteger`.
        OntologyExpression::DatatypeComplement(_)
        | OntologyExpression::Complement(_)
        | OntologyExpression::Restriction(..) => ValuePrecision::Approximate,
    }
}

/// Whether a filler's value schema judges every literal it can (all but
/// `owl:rational` ones) exactly, so that a maximum counted over those values,
/// or a complement of them, never rejects a conforming value.
pub(crate) fn counts_exactly(
    expression: &OntologyExpression,
    datatypes: DatatypeScope<'_>,
) -> bool {
    matches!(
        value_precision(expression, datatypes),
        ValuePrecision::Exact | ValuePrecision::Judged
    )
}

pub(crate) fn is_datatype(iri: &str, datatypes: &BTreeSet<String>) -> bool {
    is_builtin_datatype(iri) || datatypes.contains(iri)
}

/// Whether one `owl:withRestrictions` facet on `base` projects exactly through
/// the shared SHACL value-constraint compiler: a numeric bound on an integer or
/// decimal datatype, a temporal bound on its own temporal datatype, a length on
/// `xsd:string`, or a pattern on a datatype whose values project as strings.
pub(crate) fn facet_supported(base: &str, facet: &str, value: &Term) -> bool {
    let Term::Literal(literal) = value else {
        return false;
    };
    if is_builtin_non_xsd_datatype(base) {
        // `owl:real`, `rdf:PlainLiteral` and the rest have no SHACL datatype
        // projection to compile a facet against.
        return false;
    }
    let base_type = XsdDatatype::from_iri(base);
    let value_type = XsdDatatype::from_iri(literal.datatype_str());
    match facet {
        XSD_MIN_INCLUSIVE | XSD_MAX_INCLUSIVE | XSD_MIN_EXCLUSIVE | XSD_MAX_EXCLUSIVE => {
            let exact_number = |datatype: Option<XsdDatatype>| {
                datatype.is_some_and(|datatype| {
                    datatype.is_integer_family() || datatype == XsdDatatype::Decimal
                })
            };
            let temporal = matches!(
                base_type,
                Some(
                    XsdDatatype::Date
                        | XsdDatatype::Time
                        | XsdDatatype::DateTime
                        | XsdDatatype::DateTimeStamp
                )
            );
            (exact_number(base_type) && exact_number(value_type))
                || (temporal && value_type == base_type)
        }
        XSD_LENGTH | XSD_MIN_LENGTH | XSD_MAX_LENGTH => {
            base.strip_prefix(purrdf_xsd::datatype::XSD_NS)
                .is_some_and(crate::owl_value_space::is_string_datatype)
                && value_type.is_some_and(XsdDatatype::is_integer_family)
                && non_negative_integer(literal.value()).is_some()
        }
        XSD_PATTERN => {
            base_type.is_none_or(|datatype| {
                !datatype.is_integer_family() && datatype != XsdDatatype::Boolean
            }) && purrdf_core::xsd_regex::to_ecma_262(&xsd_pattern_as_xpath(literal.value()), "")
                .is_ok()
        }
        _ => false,
    }
}

/// An XSD `pattern` facet (XSD 1.1 Part 2 §F, implicitly anchored, with `^`
/// and `$` ordinary characters) as the equivalent XPath regular expression
/// that SHACL's `sh:pattern` searches with: the two characters escaped outside
/// character classes, and the whole anchored.
pub(crate) fn xsd_pattern_as_xpath(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 6);
    out.push_str("^(");
    let mut depth = 0_usize;
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                out.push(character);
                if let Some(escaped) = characters.next() {
                    out.push(escaped);
                }
            }
            '[' => {
                depth += 1;
                out.push(character);
            }
            ']' if depth > 0 => {
                depth -= 1;
                out.push(character);
            }
            '^' | '$' if depth == 0 => {
                out.push('\\');
                out.push(character);
            }
            _ => out.push(character),
        }
    }
    out.push_str(")$");
    out
}

/// A non-negative integer lexical form (`[+]?[0-9]+`, or a signed zero), read
/// into a `u64`.
pub(crate) fn non_negative_integer(lexical: &str) -> Option<u64> {
    let (negative, digits) = match lexical.as_bytes().first() {
        Some(b'+') => (false, &lexical[1..]),
        Some(b'-') => (true, &lexical[1..]),
        _ => (false, lexical),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if negative {
        return digits.bytes().all(|byte| byte == b'0').then_some(0);
    }
    digits.bytes().try_fold(0_u64, |value, byte| {
        value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
    })
}

/// The anonymous class expressions a class is known to be a subclass of, read
/// structurally when a domain is not a named class.
#[derive(Debug, Default)]
struct AnonymousSupers<'a> {
    canonical: BTreeSet<&'a str>,
    unions: Vec<&'a BTreeSet<String>>,
}

impl AnonymousSupers<'_> {
    fn entails(&self, expression: &OntologyExpression) -> bool {
        !self.canonical.is_empty() && self.canonical.contains(expression.canonical().as_str())
    }

    /// Whether the class is a subclass of a union whose members are among
    /// `members` — and so of the union of `members`.
    fn entails_union(&self, members: &[OntologyExpression]) -> bool {
        if self.unions.is_empty() {
            return false;
        }
        let members: BTreeSet<String> = members.iter().map(OntologyExpression::canonical).collect();
        self.unions.iter().any(|union| union.is_subset(&members))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OntologyPropertyKind {
    Generic,
    Object,
    Datatype,
    Annotation,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SourcedExpression {
    expression: OntologyExpression,
    provenance: SchemaCoverageProvenance,
}

#[derive(Debug, Clone, Default)]
struct PropertyFacts {
    declarations: BTreeSet<String>,
    provenance: BTreeSet<SchemaCoverageProvenance>,
    object_property: bool,
    datatype_property: bool,
    annotation_property: bool,
    domains: BTreeSet<SourcedExpression>,
    ranges: BTreeSet<SourcedExpression>,
    functional: BTreeSet<SchemaCoverageProvenance>,
}

impl PropertyFacts {
    const fn kind(&self) -> OntologyPropertyKind {
        // Several declarations on one IRI (punning, as PROV-O declares
        // `prov:specializationOf` an annotation and an object property) are
        // read by the OWL 2 RDF-Based Semantics (§5.3): every property is an
        // owl:ObjectProperty and may be an annotation property, while an
        // owl:DatatypeProperty's values are data values. So a datatype
        // declaration decides, then an object declaration; an annotation
        // property's value may be any term.
        if self.datatype_property {
            OntologyPropertyKind::Datatype
        } else if self.object_property {
            OntologyPropertyKind::Object
        } else if self.annotation_property {
            OntologyPropertyKind::Annotation
        } else {
            OntologyPropertyKind::Generic
        }
    }
}

/// One unshaped property admitted into a class definition.
#[derive(Debug, Clone)]
pub(crate) struct SurfaceProperty {
    pub(crate) iri: String,
    pub(crate) kind: OntologyPropertyKind,
    pub(crate) ranges: Vec<OntologyExpression>,
    pub(crate) datatype_iris: BTreeSet<String>,
    pub(crate) functional: bool,
    /// The interned source axioms supporting this property on this class.
    pub(crate) provenance: SchemaProvenanceId,
    /// The OWL restrictions on this property that the class inherits from its
    /// anonymous superclass expressions, canonically ordered. `owl:hasSelf` is
    /// never here: no schema keyword at the value location states it.
    pub(crate) restrictions: Vec<Restriction>,
    /// The classes whose restriction fragments on this property the class
    /// references: itself where it owns restrictions on it, otherwise its
    /// nearest ancestors that do. Each fragment references its own nearest
    /// owning ancestors, so a class's schema grows with the restrictions it
    /// owns, not with its depth.
    pub(crate) restriction_owners: Vec<String>,
}

/// One existing named class represented by a schema `$def`.
#[derive(Debug, Clone, Default)]
pub(crate) struct SurfaceClass {
    pub(crate) synthesized_open: bool,
    /// Whether the class is a subclass of `owl:Nothing` (`A ⊑ ⊔()`, say), so
    /// that nothing is an instance of it.
    pub(crate) unsatisfiable: bool,
    pub(crate) properties: BTreeMap<String, SurfaceProperty>,
    /// Class-level anonymous superclass expressions projected on the focus
    /// node itself: an enumeration of named individuals, the complement of a
    /// named class, or a disjunction of property restrictions.
    pub(crate) focus: Vec<OntologyExpression>,
    /// Each anonymous superclass expression component the class's schema
    /// cannot represent, rendered `expression: reason`, sorted: those the
    /// class owns, and those whose outcome differs from its owner's.
    pub(crate) unrepresented: Vec<String>,
    /// The classes whose disjunction fragments the class references: itself
    /// where it owns projected disjunctions, otherwise its nearest ancestors
    /// that do. Empty where an inherited disjunction classifies on the class
    /// otherwise than on its owner: the class then states the disjunctions it
    /// projects in `focus`.
    pub(crate) disjunction_owners: Vec<String>,
}

/// The restrictions or disjunctions one class owns on one property (or, for
/// disjunctions, on the focus node), and the nearest strict ancestors whose
/// fragments for the same slot it references.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fragment {
    pub(crate) restrictions: Vec<Restriction>,
    pub(crate) disjunctions: Vec<OntologyExpression>,
    pub(crate) parents: Vec<String>,
}

/// How much of the per-cell coverage report one build materializes.
///
/// The relation the schemas are emitted from is the same in every form; the
/// forms differ in the report rows kept beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoverageForm {
    /// One row per class/property cell, as the dense report states them.
    Dense,
    /// One default decision per property and a row only where a class differs.
    Sparse,
    /// No per-cell rows: the relation alone.
    Relation,
}

/// The bytes the coverage relation of one build needs, counted before any cell
/// or row was allocated.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RelationFootprint {
    /// The cell rows and provenance bytes of the relation in its form.
    pub(crate) required: usize,
    /// The class/property cells the relation holds.
    pub(crate) cells: usize,
    /// The part of `required` that is provenance.
    pub(crate) provenance_bytes: usize,
}

impl RelationFootprint {
    /// Refuse when the relation and `emission_bytes` of schema emitted from it
    /// together exceed `limit`.
    pub(crate) fn enforce(
        self,
        limit: usize,
        emission_bytes: usize,
    ) -> Result<(), SchemaCompileError> {
        let required = input_count(
            "coverage relation and schema bytes",
            self.required.checked_add(emission_bytes),
        )?;
        if required > limit {
            return Err(SchemaCompileError::CoverageMemoryLimit {
                limit,
                required,
                cells: self.cells,
                provenance_bytes: self.provenance_bytes,
                emission_bytes,
            });
        }
        Ok(())
    }
}

/// The distinct provenance records of one build, in first-use order, so that a
/// cell carries a four-byte index instead of its own copy of the axioms.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProvenanceTable {
    records: Vec<Vec<SchemaCoverageProvenance>>,
    /// The heap and inline bytes of each record, parallel to `records`.
    sizes: Vec<usize>,
    /// The ids ordered by their records' content, so a record is found by
    /// binary search without a second copy of it.
    order: Vec<SchemaProvenanceId>,
    /// The bytes of every distinct record.
    bytes: usize,
}

impl ProvenanceTable {
    /// The id of `record`, adding it on first sight.
    fn intern(
        &mut self,
        record: Vec<SchemaCoverageProvenance>,
    ) -> Result<SchemaProvenanceId, SchemaCompileError> {
        let position = match self
            .order
            .binary_search_by(|id| self.records[id.index()].as_slice().cmp(record.as_slice()))
        {
            Ok(found) => return Ok(self.order[found]),
            Err(position) => position,
        };
        let id = SchemaProvenanceId::new(self.records.len()).ok_or(
            SchemaCompileError::SizeOverflow {
                resource: "distinct coverage provenance records",
            },
        )?;
        let size = provenance_record_bytes(&record)?;
        self.bytes = input_count("coverage provenance bytes", self.bytes.checked_add(size))?;
        self.sizes.push(size);
        self.order.insert(position, id);
        self.records.push(record);
        Ok(id)
    }

    /// The axioms of one record.
    pub(crate) fn get(&self, id: SchemaProvenanceId) -> &[SchemaCoverageProvenance] {
        // INVARIANT: an id is only minted by `intern`, which pushes the record
        // it names, and the table it indexes is never shrunk.
        &self.records[id.index()]
    }

    fn record_bytes(&self, id: SchemaProvenanceId) -> usize {
        // INVARIANT: as `get`; `sizes` is pushed beside `records`.
        self.sizes[id.index()]
    }
}

/// The bytes one provenance record holds: its elements and their strings.
fn provenance_record_bytes(
    record: &[SchemaCoverageProvenance],
) -> Result<usize, SchemaCompileError> {
    let inline = input_count(
        "coverage provenance bytes",
        record
            .len()
            .checked_mul(size_of::<SchemaCoverageProvenance>()),
    )?;
    record.iter().try_fold(inline, |sum, provenance| {
        input_count(
            "coverage provenance bytes",
            sum.checked_add(provenance.subject.len())
                .and_then(|sum| sum.checked_add(provenance.predicate.len()))
                .and_then(|sum| sum.checked_add(provenance.object.len())),
        )
    })
}

/// Single source of truth for ontology-aware schema definitions and coverage.
#[derive(Debug, Clone)]
pub(crate) struct SchemaSurface {
    pub(crate) classes: BTreeMap<String, SurfaceClass>,
    /// The dense report under [`CoverageForm::Dense`]; under the other forms
    /// it holds no properties.
    pub(crate) report: SchemaCoverageReport,
    /// The form the coverage was built in.
    pub(crate) form: CoverageForm,
    /// The bytes the coverage relation of that form needs.
    pub(crate) relation: RelationFootprint,
    /// The sparse report, under [`CoverageForm::Sparse`] only.
    pub(crate) sparse: Option<SchemaSparseCoverageReport>,
    /// Every distinct provenance record the relation references.
    pub(crate) provenance: ProvenanceTable,
    pub(crate) class_expressions: SchemaClassExpressionReport,
    /// Every IRI declared `rdfs:Datatype` or `owl:DataRange`, or defined as a
    /// datatype by an equivalence with a data range.
    pub(crate) datatypes: BTreeSet<String>,
    /// Each defined datatype's defining data range.
    pub(crate) datatype_definitions: BTreeMap<String, OntologyExpression>,
    /// Restriction fragments by `(owner class, Some(property))` and
    /// disjunction fragments by `(owner class, None)`.
    pub(crate) fragments: BTreeMap<(String, Option<String>), Fragment>,
    /// One emitted surface property per property IRI, for the value schemas
    /// of fragments whose owner does not itself emit the property.
    pub(crate) property_templates: BTreeMap<String, SurfaceProperty>,
    /// The named classes no literal is in (see `DatatypeFacts`).
    pub(crate) literal_disjoint: BTreeSet<String>,
}

impl SchemaSurface {
    fn assert_conservation(&self) {
        let report_properties: BTreeSet<&str> = self
            .report
            .properties
            .iter()
            .map(|property| property.property_iri.as_str())
            .collect();
        debug_assert_eq!(report_properties.len(), self.report.properties.len());
        let dense = self.form == CoverageForm::Dense;
        let mut emitted = 0_usize;
        for class in self.classes.values() {
            for (property_iri, property) in &class.properties {
                debug_assert_eq!(property_iri, &property.iri);
                debug_assert!(!dense || report_properties.contains(property_iri.as_str()));
                match property.kind {
                    OntologyPropertyKind::Generic
                    | OntologyPropertyKind::Object
                    | OntologyPropertyKind::Datatype
                    | OntologyPropertyKind::Annotation => {}
                }
                if property.functional {
                    debug_assert_ne!(
                        self.provenance.get(property.provenance),
                        [] as [SchemaCoverageProvenance; 0]
                    );
                }
                debug_assert!(
                    !property
                        .restrictions
                        .iter()
                        .any(|restriction| matches!(restriction, Restriction::HasSelf))
                );
                emitted += 1;
            }
        }
        // Every emitted property has a corresponding input-derived coverage row.
        let covered = self
            .report
            .properties
            .iter()
            .map(|property| property.classes.len())
            .sum::<usize>();
        debug_assert!(!dense || emitted <= covered);
        // Never silently dropped: every anonymous class axiom carries at least
        // one component, on a class or on the axiom itself.
        for axiom in &self.class_expressions.axioms {
            debug_assert!(
                !axiom.components.is_empty()
                    || axiom
                        .classes
                        .iter()
                        .any(|class| !class.components.is_empty())
            );
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ShapeClassInfo {
    direct_properties: BTreeSet<String>,
    /// Direct constraints that prove XMLLiteral values cannot reach this cell.
    xml_excluded: BTreeSet<String>,
    closed_surfaces: Vec<ClosedSurface>,
}

#[derive(Debug, Clone, Default)]
struct ClosedSurface {
    direct_properties: BTreeSet<String>,
    ignored_properties: BTreeSet<String>,
}

impl ShapeClassInfo {
    fn closed_allows(&self, property: &str) -> bool {
        self.closed_surfaces.iter().all(|closed| {
            closed.direct_properties.contains(property)
                || closed.ignored_properties.contains(property)
        })
    }
}

#[derive(Debug, Clone)]
struct TripleRow {
    subject: Term,
    subject_key: String,
    predicate: String,
    object: Term,
    object_key: String,
}

#[derive(Debug, Clone, Copy)]
enum PropertyRelationKind {
    SubProperty,
    Equivalent,
}

/// One property axiom between two property expressions. `owl:inverseOf` is
/// stored as an equivalence with its right side inverted.
#[derive(Debug, Clone)]
struct PropertyRelation {
    left: PropertyExpression,
    right: PropertyExpression,
    kind: PropertyRelationKind,
}

// ── Anonymous class axioms ──────────────────────────────────────────────────

const HIERARCHY_REASON: &str =
    "the named superclass joins the class hierarchy, which drives domain membership";
const SHAPED_ONLY_REASON: &str =
    "shaped-only mode projects no OWL class axioms; only active SHACL target classes are emitted";
const GENERAL_INCLUSION_REASON: &str = "a general class inclusion whose subclass expression is \
     anonymous classifies instances that satisfy the expression; no named class carries it, so no \
     developer schema constraint is projected";
const SUFFICIENT_REASON: &str = "the sufficient-condition direction of owl:equivalentClass \
     classifies instances that satisfy the expression; it constrains no named class, so no \
     developer schema constraint is projected";
const DATATYPE_DEFINITION_REASON: &str = "a datatype definition: a value of the defined datatype \
     is accepted when it is typed with the datatype by name, or when it meets the defining data \
     range";
const THING_RANGE_REASON: &str =
    "a universal restriction on owl:Thing is the property's rdfs:range for every class";
const THING_INVERSE_RANGE_REASON: &str = "a universal restriction on owl:Thing over the inverse of a \
     property is that property's rdfs:domain for every class";
const DISJOINT_REASON: &str = "disjointness relates the memberships of two classes, which a \
     developer schema judging one node against one class cannot state";
const DISJOINT_UNION_REASON: &str = "a disjoint union relates the memberships of several \
     classes, which a developer schema judging one node against one class cannot state";
const CLASS_ASSERTION_REASON: &str = "a class assertion types an individual; developer schemas \
     describe classes, not individuals";
const NOT_A_CLASS_EXPRESSION_REASON: &str =
    "the resource is typed by a blank node that declares no OWL class-expression construct";
const MALFORMED_REASON: &str = "the anonymous expression is not a well-formed OWL class \
     expression; the axiom was skipped before anonymous expressions were read, so it is \
     reported rather than refused, and nothing is projected";
const HAS_KEY_REASON: &str = "a key identifies individuals of a class by their values, which no \
     developer schema judging one node states";
const UNCARRIED_REASON: &str =
    "no caller-owned class carries this axiom, so no developer schema represents it";

/// One `rdfs:subClassOf` or `owl:equivalentClass` axiom with an anonymous side.
#[derive(Debug, Clone)]
struct ClassAxiom {
    provenance: SchemaCoverageProvenance,
    /// The named classes the axiom constrains, each with the conjuncts it
    /// asserts of them (a named conjunct is a hierarchy edge).
    carriers: Vec<(String, Vec<OntologyExpression>)>,
    /// Components of the axiom that no named class carries.
    uncarried: Vec<SchemaExpressionComponent>,
    /// Whether the axiom was skipped before anonymous expressions were read,
    /// so that an ill-typed one is reported rather than refused.
    lenient: bool,
}

impl ClassAxiom {
    fn classify(
        subject: &OntologyExpression,
        object: &OntologyExpression,
        equivalent: bool,
        provenance: SchemaCoverageProvenance,
    ) -> Self {
        let mut axiom = Self {
            provenance,
            carriers: Vec::new(),
            uncarried: Vec::new(),
            lenient: false,
        };
        if equivalent {
            axiom.include(subject, object, SUFFICIENT_REASON);
            axiom.include(object, subject, SUFFICIENT_REASON);
        } else {
            axiom.include(subject, object, GENERAL_INCLUSION_REASON);
        }
        axiom.carriers.sort();
        axiom.carriers.dedup();
        axiom.uncarried.sort();
        axiom.uncarried.dedup();
        axiom
    }

    /// Record `sub ⊑ sup`. A named class carries the conjuncts of `sup`; so
    /// does each named member of a union `sub` (each member is a subclass of
    /// the union). Any other subclass expression classifies rather than
    /// constrains, and is reported as such.
    fn include(
        &mut self,
        sub: &OntologyExpression,
        sup: &OntologyExpression,
        uncarried_reason: &'static str,
    ) {
        let conjuncts: Vec<OntologyExpression> = sup.conjuncts().into_iter().cloned().collect();
        let mut stack = vec![sub];
        while let Some(expression) = stack.pop() {
            match expression {
                OntologyExpression::Named(iri) => {
                    self.carriers.push((iri.clone(), conjuncts.clone()));
                }
                OntologyExpression::Union(members) => stack.extend(members.iter().rev()),
                other => self.uncarried.push(SchemaExpressionComponent {
                    expression: other.canonical(),
                    property_iri: None,
                    outcome: SchemaExpressionOutcome::Unrepresented,
                    reason: uncarried_reason.to_owned(),
                }),
            }
        }
    }

    /// The named subclass edges `(child, parent)` this axiom asserts.
    fn edges(&self) -> impl Iterator<Item = (&str, &str)> {
        self.carriers.iter().flat_map(|(carrier, conjuncts)| {
            conjuncts.iter().filter_map(move |conjunct| match conjunct {
                OntologyExpression::Named(parent) if parent != carrier => {
                    Some((carrier.as_str(), parent.as_str()))
                }
                _ => None,
            })
        })
    }
}

// ── Expression reader ───────────────────────────────────────────────────────

/// The restriction facets of OWL 2 Mapping to RDF Graphs Table 13.
#[derive(Debug, Clone, Copy)]
enum FacetKind {
    Some,
    All,
    HasValue,
    HasSelf,
    Min,
    Max,
    Exact,
    QualifiedMin,
    QualifiedMax,
    QualifiedExact,
}

const RESTRICTION_FACETS: [(&str, FacetKind); 10] = [
    (OWL_SOME_VALUES_FROM, FacetKind::Some),
    (OWL_ALL_VALUES_FROM, FacetKind::All),
    (OWL_HAS_VALUE, FacetKind::HasValue),
    (OWL_HAS_SELF, FacetKind::HasSelf),
    (OWL_MIN_CARDINALITY, FacetKind::Min),
    (OWL_MAX_CARDINALITY, FacetKind::Max),
    (OWL_CARDINALITY, FacetKind::Exact),
    (OWL_MIN_QUALIFIED_CARDINALITY, FacetKind::QualifiedMin),
    (OWL_MAX_QUALIFIED_CARDINALITY, FacetKind::QualifiedMax),
    (OWL_QUALIFIED_CARDINALITY, FacetKind::QualifiedExact),
];

/// Reads class expressions, data ranges and property expressions out of the
/// ontology ∪ shapes dataset, under one expansion budget per request.
struct ExpressionReader<'a> {
    dataset: &'a RdfDataset,
    /// Expanded RDF expression occurrences. A cache hit consumes the same
    /// occurrence count as the original reading before copying its tree.
    nodes: usize,
    /// Decoded expressions and their original RDF relative nesting depths. A
    /// reused expression is checked at its new depth and charged for its original
    /// expanded occurrences before cloning, even if normalization
    /// flattened its expression tree.
    cache: BTreeMap<String, (OntologyExpression, usize, usize)>,
    /// Deepest absolute RDF expression depth observed in each active reading.
    depths: Vec<usize>,
    /// The most expression nodes one request may expand.
    budget: usize,
    /// The blank nodes on the path from the expression root being read: one
    /// seen again on its own path is an expression containing itself.
    path: Vec<String>,
}

impl<'a> ExpressionReader<'a> {
    fn new(dataset: &'a RdfDataset) -> Self {
        Self::with_budget(dataset, MAX_OWL_EXPRESSION_NODES)
    }

    const fn with_budget(dataset: &'a RdfDataset, budget: usize) -> Self {
        Self {
            dataset,
            nodes: 0,
            cache: BTreeMap::new(),
            depths: Vec::new(),
            budget,
            path: Vec::new(),
        }
    }

    fn expression(
        &mut self,
        term: &Term,
        depth: usize,
    ) -> Result<OntologyExpression, SchemaCompileError> {
        if depth > MAX_OWL_EXPRESSION_DEPTH {
            return Err(SchemaCompileError::LimitExceeded {
                resource: "OWL expression depth",
                limit: MAX_OWL_EXPRESSION_DEPTH,
                observed: depth,
            });
        }
        let cache_key = term.to_string();
        if let Some((relative_depth, expanded)) = self
            .cache
            .get(cache_key.as_str())
            .map(|(_, relative_depth, expanded)| (*relative_depth, *expanded))
        {
            let deepest = input_count("OWL expression depth", depth.checked_add(relative_depth))?;
            enforce_limit("OWL expression depth", deepest, MAX_OWL_EXPRESSION_DEPTH)?;
            self.count_nodes(expanded)?;
            if let Some(parent) = self.depths.last_mut() {
                *parent = (*parent).max(deepest);
            }
            return Ok(self.cache[cache_key.as_str()].0.clone());
        }
        let before = self.nodes;
        self.count_nodes(1)?;
        self.depths.push(depth);
        let parsed = match term {
            Term::NamedNode(node) => Ok(OntologyExpression::Named(node.as_str().to_owned())),
            Term::BlankNode(_) => {
                let key = term.to_string();
                if self.path.contains(&key) {
                    return Err(SchemaCompileError::InvalidOntology {
                        subject: key,
                        reason: "anonymous OWL expression contains itself; an expression must be \
                                 a finite tree"
                            .to_owned(),
                    });
                }
                self.path.push(key.clone());
                let parsed = self.anonymous(term, &key, depth);
                self.path.pop();
                parsed
            }
            _ => Err(SchemaCompileError::InvalidOntology {
                subject: term.to_string(),
                reason: "an OWL class expression or data range must be an IRI or a blank node"
                    .to_owned(),
            }),
        };
        let deepest = self.depths.pop().expect("active expression reading");
        if let Some(parent) = self.depths.last_mut() {
            *parent = (*parent).max(deepest);
        }
        let parsed = parsed?;
        self.cache.insert(
            cache_key,
            (parsed.clone(), deepest - depth, self.nodes - before),
        );
        Ok(parsed)
    }

    fn count_nodes(&mut self, count: usize) -> Result<(), SchemaCompileError> {
        self.nodes = input_count("OWL expression nodes", self.nodes.checked_add(count))?;
        enforce_limit("OWL expression nodes", self.nodes, self.budget)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one dispatch over the disjoint RDF encodings of OWL 2 Mapping Tables 12 and 13"
    )]
    fn anonymous(
        &mut self,
        term: &Term,
        key: &str,
        depth: usize,
    ) -> Result<OntologyExpression, SchemaCompileError> {
        let mut fields: BTreeMap<String, Vec<Term>> = BTreeMap::new();
        for (_, predicate, object) in
            native_quads(self.dataset, Some(term), None, None, GraphFilter::AnyGraph)
        {
            fields
                .entry(predicate.into_string())
                .or_default()
                .push(object);
        }
        let take = |name: &str| fields.get(name).map_or(&[][..], Vec::as_slice);
        let malformed = |reason: String| SchemaCompileError::InvalidOntology {
            subject: key.to_owned(),
            reason,
        };
        let restriction = [
            OWL_ON_PROPERTY,
            OWL_ON_PROPERTIES,
            OWL_ON_CLASS,
            OWL_ON_DATA_RANGE,
        ]
        .into_iter()
        .chain(RESTRICTION_FACETS.iter().map(|(facet, _)| *facet))
        .any(|predicate| !take(predicate).is_empty());
        let forms = [
            (!take(OWL_UNION_OF).is_empty(), "owl:unionOf"),
            (!take(OWL_INTERSECTION_OF).is_empty(), "owl:intersectionOf"),
            (!take(OWL_COMPLEMENT_OF).is_empty(), "owl:complementOf"),
            (!take(OWL_ONE_OF).is_empty(), "owl:oneOf"),
            (restriction, "an owl:Restriction"),
            (
                !take(OWL_ON_DATATYPE).is_empty() || !take(OWL_WITH_RESTRICTIONS).is_empty(),
                "a datatype restriction",
            ),
            (
                !take(OWL_DATATYPE_COMPLEMENT_OF).is_empty(),
                "owl:datatypeComplementOf",
            ),
        ];
        let declared: Vec<&str> = forms
            .iter()
            .filter(|(present, _)| *present)
            .map(|(_, name)| *name)
            .collect();
        if declared.is_empty() {
            return Err(malformed(
                "anonymous OWL expression declares no class-expression or data-range \
                 construct (owl:unionOf, owl:intersectionOf, owl:complementOf, owl:oneOf, an \
                 owl:Restriction, owl:onDatatype or owl:datatypeComplementOf)"
                    .to_owned(),
            ));
        }
        // OWL 2 Mapping to RDF Graphs §3.2.1: a node is at most one of a class
        // expression and a data range. A construct only Table 13 reads beside
        // one only Table 12 reads is that clash.
        let class_only = declared
            .iter()
            .find(|name| matches!(**name, "owl:complementOf" | "an owl:Restriction"));
        let range_only = declared.iter().find(|name| {
            matches!(
                **name,
                "a datatype restriction" | "owl:datatypeComplementOf"
            )
        });
        if let (Some(class_only), Some(range_only)) = (class_only, range_only) {
            return Err(malformed(format!(
                "anonymous OWL expression mixes {class_only}, a class expression, and \
                 {range_only}, a data range; a node is at most one of the two"
            )));
        }

        // Every construct on the node, and every value of each, is one reading
        // of it. The OWL 2 RDF-Based Semantics (§5) gives each reading's class
        // extension to the node, so the readings coincide and the node is read
        // as their conjunction, as an OWL 1 restriction node carrying several
        // facets is. (The OWL 2 DL mapping reads a single pattern per node and
        // leaves the rest of the node's triples unparsed.)
        // A node typed `rdfs:Datatype` (or `owl:DataRange`) is a data range, so
        // an empty union or enumeration is the empty data range and an empty
        // intersection is `rdfs:Literal`, not `owl:Nothing` and `owl:Thing`.
        let data_range = take(rdf::TYPE).iter().any(|type_| {
            matches!(type_, Term::NamedNode(node) if matches!(node.as_str(), RDFS_DATATYPE | OWL_DATA_RANGE))
        });
        let mut readings: Vec<OntologyExpression> = Vec::new();
        for head in take(OWL_UNION_OF) {
            let members = self.boolean_members(head, depth + 1, key)?;
            readings.push(union_of(members, data_range));
        }
        for head in take(OWL_INTERSECTION_OF) {
            let members = self.boolean_members(head, depth + 1, key)?;
            readings.push(intersection_of(members, data_range));
        }
        for inner in take(OWL_COMPLEMENT_OF) {
            readings.push(OntologyExpression::Complement(Box::new(
                self.expression(inner, depth + 1)?,
            )));
        }
        for inner in take(OWL_DATATYPE_COMPLEMENT_OF) {
            readings.push(OntologyExpression::DatatypeComplement(Box::new(
                self.expression(inner, depth + 1)?,
            )));
        }
        for head in take(OWL_ONE_OF) {
            readings.push(self.one_of(head, key, data_range)?);
        }
        if declared.contains(&"a datatype restriction") {
            let (bases, heads) = (take(OWL_ON_DATATYPE), take(OWL_WITH_RESTRICTIONS));
            if bases.is_empty() || heads.is_empty() {
                // Report the missing half of the pair.
                single(bases, OWL_ON_DATATYPE, key)?;
                single(heads, OWL_WITH_RESTRICTIONS, key)?;
            }
            for base in bases {
                let Term::NamedNode(node) = base else {
                    return Err(malformed(format!(
                        "owl:onDatatype must name a datatype IRI; found {base}"
                    )));
                };
                for head in heads {
                    let reading = self.datatype_restriction(node.as_str().to_owned(), head, key)?;
                    readings.push(reading);
                }
            }
        }
        if restriction {
            readings.extend(self.restriction_readings(&fields, key, depth)?);
        }
        conjunction(readings)
    }

    /// The restrictions one `owl:Restriction` node states: one per pair of a
    /// property expression it restricts and a facet value it carries (and,
    /// for a qualified cardinality, a qualifier).
    fn restriction_readings(
        &mut self,
        fields: &BTreeMap<String, Vec<Term>>,
        key: &str,
        depth: usize,
    ) -> Result<Vec<OntologyExpression>, SchemaCompileError> {
        let take = |name: &str| fields.get(name).map_or(&[][..], Vec::as_slice);
        let malformed = |reason: String| SchemaCompileError::InvalidOntology {
            subject: key.to_owned(),
            reason,
        };
        let mut properties = Vec::new();
        for one in take(OWL_ON_PROPERTY) {
            properties.push(RestrictedProperty::One(self.property_expression(one)?));
        }
        for head in take(OWL_ON_PROPERTIES) {
            let mut members = Vec::new();
            for item in self.list_items(head, key)? {
                match item {
                    Term::NamedNode(node) => members.push(node.into_string()),
                    other => {
                        return Err(malformed(format!(
                            "owl:onProperties members must be data property IRIs; found {other}"
                        )));
                    }
                }
            }
            if members.is_empty() {
                return Err(malformed(
                    "owl:onProperties requires at least one property".to_owned(),
                ));
            }
            members.sort();
            members.dedup();
            properties.push(RestrictedProperty::Many(members));
        }
        if properties.is_empty() {
            return Err(malformed(
                "owl:Restriction declares no owl:onProperty; a restriction must name the \
                 property it restricts"
                    .to_owned(),
            ));
        }
        properties.sort();
        properties.dedup();
        let mut qualifiers = Vec::new();
        for one in take(OWL_ON_CLASS).iter().chain(take(OWL_ON_DATA_RANGE)) {
            qualifiers.push(self.expression(one, depth + 1)?);
        }
        qualifiers.sort();
        qualifiers.dedup();
        let mut restrictions = Vec::new();
        let mut qualified = false;
        for (facet, kind) in RESTRICTION_FACETS {
            for value in take(facet) {
                let qualified_by =
                    |count: u64, make: fn(u64, Option<OntologyExpression>) -> Restriction| {
                        if qualifiers.is_empty() {
                            return Err(malformed(format!(
                                "<{facet}> requires an owl:onClass or owl:onDataRange qualifier"
                            )));
                        }
                        Ok(qualifiers
                            .iter()
                            .map(|qualifier| make(count, Some(qualifier.clone())))
                            .collect::<Vec<_>>())
                    };
                match kind {
                    FacetKind::Some => {
                        restrictions
                            .push(Restriction::SomeValues(self.expression(value, depth + 1)?));
                    }
                    FacetKind::All => {
                        restrictions
                            .push(Restriction::AllValues(self.expression(value, depth + 1)?));
                    }
                    FacetKind::HasValue => {
                        restrictions
                            .push(Restriction::HasValue(ExpressionTerm::new(value.clone())));
                    }
                    FacetKind::HasSelf => {
                        has_self_value(value, key)?;
                        restrictions.push(Restriction::HasSelf);
                    }
                    FacetKind::Min => {
                        restrictions.push(Restriction::Min(cardinality(value, facet, key)?, None));
                    }
                    FacetKind::Max => {
                        restrictions.push(Restriction::Max(cardinality(value, facet, key)?, None));
                    }
                    FacetKind::Exact => {
                        restrictions
                            .push(Restriction::Exact(cardinality(value, facet, key)?, None));
                    }
                    FacetKind::QualifiedMin => {
                        qualified = true;
                        restrictions.extend(qualified_by(
                            cardinality(value, facet, key)?,
                            Restriction::Min,
                        )?);
                    }
                    FacetKind::QualifiedMax => {
                        qualified = true;
                        restrictions.extend(qualified_by(
                            cardinality(value, facet, key)?,
                            Restriction::Max,
                        )?);
                    }
                    FacetKind::QualifiedExact => {
                        qualified = true;
                        restrictions.extend(qualified_by(
                            cardinality(value, facet, key)?,
                            Restriction::Exact,
                        )?);
                    }
                }
            }
        }
        if !qualifiers.is_empty() && !qualified {
            return Err(malformed(
                "owl:onClass/owl:onDataRange qualifies no qualified cardinality".to_owned(),
            ));
        }
        if restrictions.is_empty() {
            return Err(malformed(format!(
                "owl:Restriction on {} declares no constraint (owl:someValuesFrom, \
                 owl:allValuesFrom, owl:hasValue, owl:hasSelf or a cardinality)",
                properties[0].canonical()
            )));
        }
        restrictions.sort();
        restrictions.dedup();
        if properties
            .iter()
            .any(|property| matches!(property, RestrictedProperty::Many(_)))
            && restrictions.iter().any(|restriction| {
                !matches!(
                    restriction,
                    Restriction::SomeValues(_) | Restriction::AllValues(_)
                )
            })
        {
            return Err(malformed(
                "owl:onProperties is defined only with owl:someValuesFrom or owl:allValuesFrom"
                    .to_owned(),
            ));
        }
        let readings = input_count(
            "OWL restriction readings",
            properties.len().checked_mul(restrictions.len()),
        )?;
        let mut members = Vec::with_capacity(readings);
        for property in &properties {
            for restriction in &restrictions {
                members.push(OntologyExpression::Restriction(
                    property.clone(),
                    Box::new(restriction.clone()),
                ));
            }
        }
        Ok(members)
    }

    /// Whether a blank node declares any OWL class-expression or data-range
    /// construct, the predicates [`Self::expression`] dispatches on.
    fn declares_construct(&self, term: &Term) -> bool {
        native_quads(self.dataset, Some(term), None, None, GraphFilter::AnyGraph)
            .iter()
            .any(|(_, predicate, _)| {
                [
                    OWL_UNION_OF,
                    OWL_INTERSECTION_OF,
                    OWL_COMPLEMENT_OF,
                    OWL_ONE_OF,
                    OWL_ON_PROPERTY,
                    OWL_ON_PROPERTIES,
                    OWL_ON_CLASS,
                    OWL_ON_DATA_RANGE,
                    OWL_ON_DATATYPE,
                    OWL_WITH_RESTRICTIONS,
                    OWL_DATATYPE_COMPLEMENT_OF,
                ]
                .into_iter()
                .chain(RESTRICTION_FACETS.iter().map(|(facet, _)| *facet))
                .any(|construct| predicate.as_str() == construct)
            })
    }

    /// Read a property expression: an IRI, or a blank node that is
    /// `owl:inverseOf` exactly one named property.
    fn property_expression(&self, term: &Term) -> Result<PropertyExpression, SchemaCompileError> {
        match term {
            Term::NamedNode(node) => Ok(PropertyExpression::Named(node.as_str().to_owned())),
            Term::BlankNode(_) => match objects_of(self.dataset, term, OWL_INVERSE_OF).as_slice() {
                [Term::NamedNode(node)] => {
                    Ok(PropertyExpression::Inverse(node.as_str().to_owned()))
                }
                _ => Err(SchemaCompileError::InvalidOntology {
                    subject: term.to_string(),
                    reason: "an anonymous property expression must be owl:inverseOf exactly one \
                             named property"
                        .to_owned(),
                }),
            },
            _ => Err(SchemaCompileError::InvalidOntology {
                subject: term.to_string(),
                reason: "a property expression must be an IRI or an owl:inverseOf blank node"
                    .to_owned(),
            }),
        }
    }

    /// The items of an RDF list, read by the strict walker
    /// ([`DatasetView::rdf_list_strict`](::purrdf_rdf::DatasetView::rdf_list_strict)):
    /// OWL 2 Mapping to RDF Graphs §3.1 reads a sequence only from a
    /// well-formed collection, so a malformed or cyclic one is refused rather
    /// than read short.
    fn list_items(&self, head: &Term, owner: &str) -> Result<Vec<Term>, SchemaCompileError> {
        let malformed = |reason: String| SchemaCompileError::InvalidOntology {
            subject: owner.to_owned(),
            reason,
        };
        let items = match crate::data::resolve_id(self.dataset, head) {
            Some(head_id) => ::purrdf_rdf::DatasetView::rdf_list_strict(
                self.dataset,
                head_id,
                ::purrdf_rdf::GraphMatch::Any,
            )
            .map_err(|error| malformed(format!("OWL expression list at {head}: {error}")))?,
            None => {
                return Err(malformed(format!(
                    "OWL expression list must be an RDF list; found {head}"
                )));
            }
        };
        enforce_limit(
            "OWL expression list members",
            items.len(),
            self.dataset.term_count(),
        )?;
        Ok(items
            .into_iter()
            .map(|item| crate::term::term_id_to_native(self.dataset, item))
            .collect())
    }

    /// The members of an `owl:unionOf`/`owl:intersectionOf` list, each read as
    /// an expression.
    fn boolean_members(
        &mut self,
        head: &Term,
        depth: usize,
        owner: &str,
    ) -> Result<Vec<OntologyExpression>, SchemaCompileError> {
        let items = self.list_items(head, owner)?;
        let mut members = Vec::with_capacity(items.len());
        for item in &items {
            members.push(self.expression(item, depth)?);
        }
        members.sort();
        members.dedup();
        Ok(members)
    }

    /// An `owl:oneOf` list. An empty one denotes nothing: the OWL 2 Mapping
    /// (Table 18) reads `C owl:oneOf ()` as `C ≡ owl:Nothing`.
    fn one_of(
        &self,
        head: &Term,
        owner: &str,
        data_range: bool,
    ) -> Result<OntologyExpression, SchemaCompileError> {
        let malformed = |reason: String| SchemaCompileError::InvalidOntology {
            subject: owner.to_owned(),
            reason,
        };
        let items = self.list_items(head, owner)?;
        if items.is_empty() {
            return Ok(if data_range {
                OntologyExpression::OneOf(Vec::new())
            } else {
                OntologyExpression::Named(OWL_NOTHING.to_owned())
            });
        }
        let mut members = Vec::with_capacity(items.len());
        for item in items {
            if matches!(item, Term::Triple(_)) {
                return Err(malformed(format!(
                    "owl:oneOf member {item} is a triple term, neither an individual nor a literal"
                )));
            }
            members.push(ExpressionTerm::new(item));
        }
        if members.iter().any(ExpressionTerm::is_literal)
            && !members.iter().all(ExpressionTerm::is_literal)
        {
            return Err(malformed(
                "owl:oneOf mixes individuals and literals; an enumeration is of one kind"
                    .to_owned(),
            ));
        }
        members.sort();
        members.dedup();
        Ok(OntologyExpression::OneOf(members))
    }

    fn datatype_restriction(
        &self,
        base: String,
        head: &Term,
        owner: &str,
    ) -> Result<OntologyExpression, SchemaCompileError> {
        let malformed = |reason: String| SchemaCompileError::InvalidOntology {
            subject: owner.to_owned(),
            reason,
        };
        // An empty `owl:withRestrictions` restricts nothing: the range is the
        // base datatype itself.
        let items = self.list_items(head, owner)?;
        let mut facets = Vec::with_capacity(items.len());
        for item in items {
            if !matches!(item, Term::BlankNode(_)) {
                return Err(malformed(format!(
                    "facet restriction {item} must be a blank node"
                )));
            }
            let quads = native_quads(self.dataset, Some(&item), None, None, GraphFilter::AnyGraph);
            match quads.as_slice() {
                [(_, facet, value @ Term::Literal(literal))] => {
                    // A pattern outside the XSD regular-expression language is
                    // a broken facet, refused as `sh:pattern` is; one that is
                    // valid but has no ECMA-262 translation is reported.
                    if facet.as_str() == XSD_PATTERN {
                        use purrdf_core::xsd_regex::Ecma262Error;
                        if let Err(error @ (Ecma262Error::Source(_) | Ecma262Error::Syntax(_))) =
                            purrdf_core::xsd_regex::to_ecma_262(
                                &xsd_pattern_as_xpath(literal.value()),
                                "",
                            )
                        {
                            return Err(malformed(format!(
                                "xsd:pattern facet {value} is not an XSD regular expression \
                                 ({error})"
                            )));
                        }
                    }
                    facets.push((
                        facet.as_str().to_owned(),
                        ExpressionTerm::new(value.clone()),
                    ));
                }
                _ => {
                    return Err(malformed(format!(
                        "facet restriction {item} must carry exactly one facet with a literal \
                         value"
                    )));
                }
            }
        }
        facets.sort();
        facets.dedup();
        Ok(OntologyExpression::DatatypeRestriction(base, facets))
    }
}

/// Refuse a data range standing where a class expression is required.
fn refuse_data_range_as_class(
    expression: &OntologyExpression,
    term: &Term,
) -> Result<(), SchemaCompileError> {
    if expression.has_data_only_construct() {
        return Err(SchemaCompileError::InvalidOntology {
            subject: term.to_string(),
            reason: format!(
                "the data range {} stands where a class expression is required",
                expression.canonical()
            ),
        });
    }
    Ok(())
}

/// An `owl:equivalentClass` or `rdfs:subClassOf` axiom with an anonymous
/// side, read but not yet classified: whether it defines a datatype depends on
/// every datatype declaration and definition in the request.
struct PendingAxiom {
    subject_term: Term,
    object_term: Term,
    subject: OntologyExpression,
    object: OntologyExpression,
    equivalent: bool,
    /// Whether the axiom was skipped before anonymous expressions were read,
    /// so that a malformed one is reported rather than refused.
    lenient: bool,
    provenance: SchemaCoverageProvenance,
}

impl PendingAxiom {
    /// The datatype this axiom defines and its defining data range, when it is
    /// `DT owl:equivalentClass DR` (OWL 2 Structural Specification §9.4).
    fn datatype_definition(
        &self,
        datatypes: &BTreeSet<String>,
    ) -> Option<(&str, &OntologyExpression)> {
        if !self.equivalent {
            return None;
        }
        match (&self.subject, &self.object) {
            (OntologyExpression::Named(name), range) | (range, OntologyExpression::Named(name))
                if is_data_range(range, datatypes) =>
            {
                Some((name, range))
            }
            _ => None,
        }
    }
}

/// Whether an expression is a data range: no class-only construct, and a
/// data-only construct or only datatypes as named members.
pub(crate) fn is_data_range(expression: &OntologyExpression, datatypes: &BTreeSet<String>) -> bool {
    !expression.has_class_only_construct()
        && (expression.has_data_only_construct()
            || expression.all_named_members_match(&|iri| is_datatype(iri, datatypes)))
}

/// `owl:unionOf` over `members` (sorted and deduplicated), by its meaning
/// under the OWL 2 RDF-Based Semantics: the union of no class is
/// `owl:Nothing` (of no data range, the empty enumeration), and the union of
/// one is that one.
fn union_of(mut members: Vec<OntologyExpression>, data_range: bool) -> OntologyExpression {
    match members.len() {
        0 if data_range => OntologyExpression::OneOf(Vec::new()),
        0 => OntologyExpression::Named(OWL_NOTHING.to_owned()),
        1 => members.pop().expect("one member"),
        _ => OntologyExpression::Union(members),
    }
}

/// `owl:intersectionOf` over `members`: the intersection of no class is
/// `owl:Thing` (of no data range, `rdfs:Literal`), and of one is that one.
fn intersection_of(mut members: Vec<OntologyExpression>, data_range: bool) -> OntologyExpression {
    match members.len() {
        0 if data_range => OntologyExpression::Named(RDFS_LITERAL.to_owned()),
        0 => OntologyExpression::Named(OWL_THING.to_owned()),
        1 => members.pop().expect("one member"),
        _ => OntologyExpression::Intersection(members),
    }
}

/// One expression for the readings of one node: the reading itself, or the
/// intersection of the distinct readings, nested intersections flattened.
fn conjunction(
    readings: Vec<OntologyExpression>,
) -> Result<OntologyExpression, SchemaCompileError> {
    let mut members = Vec::with_capacity(readings.len());
    for reading in readings {
        match reading {
            OntologyExpression::Intersection(inner) => members.extend(inner),
            other => members.push(other),
        }
    }
    members.sort();
    members.dedup();
    match members.len() {
        0 => unreachable!("a node with a construct has a reading"),
        1 => Ok(members.pop().expect("one reading")),
        _ => Ok(OntologyExpression::Intersection(members)),
    }
}

fn single<'t>(
    values: &'t [Term],
    predicate: &str,
    owner: &str,
) -> Result<&'t Term, SchemaCompileError> {
    match values {
        [one] => Ok(one),
        _ => Err(SchemaCompileError::InvalidOntology {
            subject: owner.to_owned(),
            reason: format!(
                "<{predicate}> has {} values on one expression; exactly one is required",
                values.len()
            ),
        }),
    }
}

/// A cardinality: a literal of `xsd:integer` or a datatype derived from it,
/// whose value is a non-negative integer.
fn cardinality(value: &Term, facet: &str, owner: &str) -> Result<u64, SchemaCompileError> {
    let malformed = |reason: String| SchemaCompileError::InvalidOntology {
        subject: owner.to_owned(),
        reason,
    };
    let Term::Literal(literal) = value else {
        return Err(malformed(format!(
            "<{facet}> requires a non-negative integer literal; found {value}"
        )));
    };
    if !XsdDatatype::from_iri(literal.datatype_str()).is_some_and(XsdDatatype::is_integer_family) {
        return Err(malformed(format!(
            "<{facet}> requires a non-negative integer literal; found {value}"
        )));
    }
    saturating_count(literal.value()).ok_or_else(|| {
        malformed(format!(
            "<{facet}> requires a non-negative integer literal; found {value}"
        ))
    })
}

/// A cardinality's count: the non-negative integer a lexical form denotes
/// (after the `collapse` whitespace facet), with every count beyond
/// `u64::MAX` read as `u64::MAX`. No finite set of values tells those counts
/// apart: a maximum that large holds of every instance, and a minimum that
/// large of none, exactly as the larger count does.
fn saturating_count(lexical: &str) -> Option<u64> {
    let lexical = lexical.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    let (negative, digits) = match lexical.as_bytes().first() {
        Some(b'+') => (false, &lexical[1..]),
        Some(b'-') => (true, &lexical[1..]),
        _ => (false, lexical),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.bytes().all(|byte| byte == b'0') {
        return Some(0);
    }
    if negative {
        return None;
    }
    Some(digits.bytes().fold(0_u64, |value, byte| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    }))
}

/// `owl:hasSelf` takes exactly the literal `true` (OWL 2 Mapping Table 13).
fn has_self_value(value: &Term, owner: &str) -> Result<(), SchemaCompileError> {
    match value {
        Term::Literal(literal)
            if literal.datatype_str() == XSD_BOOLEAN && matches!(literal.value(), "true" | "1") =>
        {
            Ok(())
        }
        _ => Err(SchemaCompileError::InvalidOntology {
            subject: owner.to_owned(),
            reason: format!("owl:hasSelf requires the literal true; found {value}"),
        }),
    }
}

/// Catalog every property a restriction in `expression` names. The axiom
/// that names it is provenance only on the classes that carry the axiom.
fn catalog_restrictions(
    expression: &OntologyExpression,
    properties: &mut BTreeMap<String, PropertyFacts>,
) -> Result<(), SchemaCompileError> {
    expression.visit_restrictions(&mut |on, _restriction| {
        for iri in on.iris() {
            let facts = property_entry(properties, iri);
            facts.declarations.insert(OWL_ON_PROPERTY.to_owned());
        }
        Ok(())
    })
}

// ── Surface derivation ──────────────────────────────────────────────────────

/// Build the deterministic class/property relation for one request.
pub(crate) fn build(
    request: &SchemaCompileRequest<'_>,
) -> Result<SchemaSurface, SchemaCompileError> {
    build_form(request, CoverageForm::Dense)
}

/// Only emitters consume the per-class property maps and fragment templates.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Emit,
    Report,
}

pub(crate) fn reports(
    request: &SchemaCompileRequest<'_>,
    form: CoverageForm,
) -> Result<SchemaSurface, SchemaCompileError> {
    build_inner(request, form, Purpose::Report)
}

pub(crate) fn build_form(
    request: &SchemaCompileRequest<'_>,
    form: CoverageForm,
) -> Result<SchemaSurface, SchemaCompileError> {
    build_inner(request, form, Purpose::Emit)
}

/// Build the relation and the coverage report in the stated form.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the sorted schema rows, dispatching each axiom kind"
)]
fn build_inner(
    request: &SchemaCompileRequest<'_>,
    form: CoverageForm,
    purpose: Purpose,
) -> Result<SchemaSurface, SchemaCompileError> {
    let union = RdfDataset::union(&[request.ontology(), request.shapes().shapes_dataset.as_ref()])?;
    let mut rows = dataset_rows(&union);
    rows.sort_by(|left, right| {
        left.subject_key
            .cmp(&right.subject_key)
            .then_with(|| left.predicate.cmp(&right.predicate))
            .then_with(|| left.object_key.cmp(&right.object_key))
    });
    rows.dedup_by(|left, right| {
        left.subject == right.subject
            && left.predicate == right.predicate
            && left.object == right.object
    });

    let shape_classes = shape_class_info(request.shapes())?;
    let mut properties: BTreeMap<String, PropertyFacts> = BTreeMap::new();
    let mut explicit_classes = BTreeSet::new();
    let mut datatypes = BTreeSet::new();
    let mut subclass_relations = Vec::new();
    let mut equivalent_class_relations = Vec::new();
    let mut property_relations = Vec::new();
    let mut named_equivalences: Vec<(String, String)> = Vec::new();
    let mut pending_axioms: Vec<PendingAxiom> = Vec::new();
    let mut other_axioms: Vec<AxiomLevel> = Vec::new();
    // Named classes declared disjoint with rdfs:Literal, which no literal is
    // in (closed under the hierarchy below).
    let mut literal_disjoint: BTreeSet<String> = BTreeSet::new();
    let mut named_constructors: BTreeMap<String, String> = BTreeMap::new();
    let mut symmetric: BTreeSet<String> = BTreeSet::new();
    let mut reader = ExpressionReader::new(&union);

    for (class, info) in &shape_classes {
        explicit_classes.insert(class.clone());
        for property in &info.direct_properties {
            let facts = property_entry(&mut properties, property);
            facts.declarations.insert("sh:path".to_owned());
            facts.provenance.insert(SchemaCoverageProvenance {
                subject: class.clone(),
                predicate: crate::model::sh::PATH.to_owned(),
                object: format!("<{property}>"),
            });
        }
    }

    // Keep only the facts extracted from each row as the expression cache grows.
    for triple in rows {
        let row = &triple;
        match row.predicate.as_str() {
            rdfs::SUB_CLASS_OF | OWL_EQUIVALENT_CLASS => {
                let equivalent = row.predicate == OWL_EQUIVALENT_CLASS;
                if let (Some(child), Some(parent)) =
                    (named_iri(&row.subject), named_iri(&row.object))
                {
                    if equivalent {
                        // Two classes, or a datatype and its definition; which
                        // is decided once every datatype is known.
                        named_equivalences.push((child.to_owned(), parent.to_owned()));
                    } else {
                        explicit_classes.insert(child.to_owned());
                        explicit_classes.insert(parent.to_owned());
                        subclass_relations.push((child.to_owned(), parent.to_owned()));
                    }
                    continue;
                }
                // An axiom with an anonymous subject was skipped before
                // anonymous expressions were read, so a malformed one is
                // reported rather than refused; one with a named subject and an
                // anonymous object was refused, and still is when malformed.
                let lenient = !matches!(row.subject, Term::NamedNode(_));
                let read = (|| {
                    let subject = reader.expression(&row.subject, 0)?;
                    let object = reader.expression(&row.object, 0)?;
                    if !equivalent {
                        refuse_data_range_as_class(&subject, &row.subject)?;
                        refuse_data_range_as_class(&object, &row.object)?;
                    }
                    Ok::<_, SchemaCompileError>((subject, object))
                })();
                let (subject, object) = match read {
                    Ok(sides) => sides,
                    Err(_) if lenient => {
                        other_axioms.push(malformed_axiom(row));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let provenance = SchemaCoverageProvenance {
                    subject: subject.provenance_subject(),
                    predicate: row.predicate.clone(),
                    object: object.canonical(),
                };
                catalog_restrictions(&subject, &mut properties)?;
                catalog_restrictions(&object, &mut properties)?;
                pending_axioms.push(PendingAxiom {
                    subject_term: row.subject.clone(),
                    object_term: row.object.clone(),
                    subject,
                    object,
                    equivalent,
                    lenient,
                    provenance,
                });
            }
            RDFS_SUB_PROPERTY_OF | OWL_EQUIVALENT_PROPERTY | OWL_INVERSE_OF => {
                // `_:x owl:inverseOf p` with a blank subject defines an inverse
                // property expression; it is read where that expression is used.
                if row.predicate == OWL_INVERSE_OF && matches!(row.subject, Term::BlankNode(_)) {
                    continue;
                }
                let sides = reader
                    .property_expression(&row.subject)
                    .and_then(|left| Ok((left, reader.property_expression(&row.object)?)));
                let (left, mut right) = match sides {
                    Ok(sides) => sides,
                    // Skipped before anonymous expressions were read: reported.
                    Err(_) if !matches!(row.subject, Term::NamedNode(_)) => {
                        other_axioms.push(malformed_axiom(row));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let provenance = SchemaCoverageProvenance {
                    subject: left.provenance_subject(),
                    predicate: row.predicate.clone(),
                    object: right.canonical(),
                };
                let left_facts = property_entry(&mut properties, left.iri());
                left_facts
                    .declarations
                    .insert(format!("{}:subject", row.predicate));
                left_facts.provenance.insert(provenance.clone());
                let right_facts = property_entry(&mut properties, right.iri());
                right_facts
                    .declarations
                    .insert(format!("{}:object", row.predicate));
                right_facts.provenance.insert(provenance);
                let kind = match row.predicate.as_str() {
                    RDFS_SUB_PROPERTY_OF => PropertyRelationKind::SubProperty,
                    OWL_EQUIVALENT_PROPERTY => PropertyRelationKind::Equivalent,
                    _ => {
                        // `p owl:inverseOf q` is `p` equivalent to the inverse of `q`.
                        right = match right {
                            PropertyExpression::Named(iri) => PropertyExpression::Inverse(iri),
                            PropertyExpression::Inverse(iri) => PropertyExpression::Named(iri),
                        };
                        PropertyRelationKind::Equivalent
                    }
                };
                property_relations.push(PropertyRelation { left, right, kind });
            }
            // Each of these was skipped before anonymous expressions were read,
            // so a malformed one is reported rather than refused.
            OWL_DISJOINT_WITH => {
                if let (Some(left), Some(right)) = (named_iri(&row.subject), named_iri(&row.object))
                {
                    if right == RDFS_LITERAL {
                        literal_disjoint.insert(left.to_owned());
                    }
                    if left == RDFS_LITERAL {
                        literal_disjoint.insert(right.to_owned());
                    }
                }
                match disjoint_axiom(&mut reader, row) {
                    Ok(Some(axiom)) => other_axioms.push(axiom),
                    Ok(None) => {}
                    Err(_) => other_axioms.push(malformed_axiom(row)),
                }
            }
            OWL_DISJOINT_UNION_OF | OWL_MEMBERS => {
                if row.predicate == OWL_MEMBERS
                    && !objects_of(&union, &row.subject, rdf::TYPE)
                        .iter()
                        .any(|kind| named_iri(kind) == Some(OWL_ALL_DISJOINT_CLASSES))
                {
                    continue;
                }
                if row.predicate == OWL_MEMBERS
                    && let Ok(items) = reader.list_items(&row.object, &row.subject.to_string())
                    && items
                        .iter()
                        .any(|item| named_iri(item) == Some(RDFS_LITERAL))
                {
                    literal_disjoint.extend(
                        items
                            .iter()
                            .filter_map(named_iri)
                            .filter(|iri| *iri != RDFS_LITERAL)
                            .map(str::to_owned),
                    );
                }
                match members_axiom(&mut reader, row) {
                    Ok(Some(axiom)) => other_axioms.push(axiom),
                    Ok(None) => {}
                    Err(_) => other_axioms.push(malformed_axiom(row)),
                }
            }
            OWL_HAS_KEY if !matches!(row.subject, Term::NamedNode(_)) => {
                match has_key_axiom(&mut reader, row) {
                    Ok(axiom) => other_axioms.push(axiom),
                    Err(_) => other_axioms.push(malformed_axiom(row)),
                }
            }
            rdf::TYPE if matches!(row.object, Term::BlankNode(_)) => {
                match class_assertion_axiom(&mut reader, row) {
                    Ok(axiom) => other_axioms.push(axiom),
                    Err(_) => other_axioms.push(malformed_axiom(row)),
                }
            }
            predicate => {
                let Some(subject_iri) = named_iri(&row.subject) else {
                    continue;
                };
                if is_construct_predicate(predicate) {
                    // A class constructor on an IRI: the IRI names the class the
                    // construct describes (OWL 2 Mapping to RDF Graphs reads it
                    // as an equivalence), read once every row is seen.
                    named_constructors
                        .entry(subject_iri.to_owned())
                        .or_insert_with(|| predicate.to_owned());
                }
                match predicate {
                    rdf::TYPE => {
                        let Some(type_iri) = named_iri(&row.object) else {
                            continue;
                        };
                        match type_iri {
                            RDF_PROPERTY
                            | OWL_OBJECT_PROPERTY
                            | OWL_DATATYPE_PROPERTY
                            | OWL_ANNOTATION_PROPERTY
                            | OWL_FUNCTIONAL_PROPERTY
                            | OWL_INVERSE_FUNCTIONAL_PROPERTY => {
                                let facts = property_entry(&mut properties, subject_iri);
                                facts.declarations.insert(type_iri.to_owned());
                                let provenance = axiom_provenance(subject_iri, rdf::TYPE, type_iri);
                                facts.provenance.insert(provenance.clone());
                                match type_iri {
                                    OWL_OBJECT_PROPERTY => facts.object_property = true,
                                    OWL_DATATYPE_PROPERTY => facts.datatype_property = true,
                                    OWL_ANNOTATION_PROPERTY => facts.annotation_property = true,
                                    OWL_FUNCTIONAL_PROPERTY => {
                                        facts.functional.insert(provenance);
                                    }
                                    _ => {}
                                }
                            }
                            rdfs::CLASS | OWL_CLASS => {
                                explicit_classes.insert(subject_iri.to_owned());
                            }
                            RDFS_DATATYPE | OWL_DATA_RANGE => {
                                datatypes.insert(subject_iri.to_owned());
                            }
                            OWL_SYMMETRIC_PROPERTY => {
                                symmetric.insert(subject_iri.to_owned());
                            }
                            _ => {}
                        }
                    }
                    RDFS_DOMAIN | rdfs::RANGE => {
                        let expression = reader.expression(&row.object, 0)?;
                        let provenance = SchemaCoverageProvenance {
                            subject: subject_iri.to_owned(),
                            predicate: predicate.to_owned(),
                            object: expression.canonical(),
                        };
                        catalog_restrictions(&expression, &mut properties)?;
                        let sourced = SourcedExpression {
                            expression,
                            provenance: provenance.clone(),
                        };
                        let facts = property_entry(&mut properties, subject_iri);
                        facts.declarations.insert(predicate.to_owned());
                        facts.provenance.insert(provenance);
                        if predicate == RDFS_DOMAIN {
                            facts.domains.insert(sourced);
                        } else {
                            facts.ranges.insert(sourced);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Datatype definitions (OWL 2 Structural Specification §9.4): an
    // equivalence between a datatype and a data range defines the datatype.
    // A definition can make another equivalence a definition, so this runs to
    // a fixpoint, bounded by the number of equivalences.
    for (class, predicate) in &named_constructors {
        let term = Term::NamedNode(NamedNode::new_unchecked(class.as_str()));
        match reader.anonymous(&term, class, 0) {
            Ok(object) => {
                catalog_restrictions(&object, &mut properties)?;
                pending_axioms.push(PendingAxiom {
                    subject_term: term.clone(),
                    object_term: term,
                    provenance: SchemaCoverageProvenance {
                        subject: class.clone(),
                        predicate: predicate.clone(),
                        object: object.canonical(),
                    },
                    subject: OntologyExpression::Named(class.clone()),
                    object,
                    equivalent: true,
                    lenient: true,
                });
            }
            // Skipped before anonymous expressions were read: reported.
            Err(_) => other_axioms.push((
                SchemaCoverageProvenance {
                    subject: class.clone(),
                    predicate: predicate.clone(),
                    object: ANONYMOUS_INDIVIDUAL.to_owned(),
                },
                vec![axiom_component(
                    ANONYMOUS_INDIVIDUAL.to_owned(),
                    SchemaExpressionOutcome::Unrepresented,
                    MALFORMED_REASON,
                )],
            )),
        }
    }

    // Pending axioms own their terms. Release the graph and expression cache
    // before computing the hierarchy and counting the coverage relation.
    drop(reader);
    drop(union);

    // The datatypes known before any definition is read: the declared ones.
    // An object property ranging over a datatype only these name is refused,
    // as it always was; one ranging over a defined or newly recognised
    // datatype is accepted, as it always was.
    let declared_datatypes = datatypes.clone();
    let mut datatype_definitions: BTreeMap<String, OntologyExpression> = BTreeMap::new();
    let mut datatype_axioms: Vec<AxiomLevel> = Vec::new();
    loop {
        let known = datatypes.len();
        named_equivalences.retain(|(left, right)| {
            match (
                is_datatype(left, &datatypes),
                is_datatype(right, &datatypes),
            ) {
                (false, false) => true,
                (true, true) => false,
                (left_is_datatype, _) => {
                    let (defined, by) = if left_is_datatype {
                        (right, left)
                    } else {
                        (left, right)
                    };
                    datatypes.insert(defined.clone());
                    datatype_definitions
                        .entry(defined.clone())
                        .or_insert_with(|| OntologyExpression::Named(by.clone()));
                    false
                }
            }
        });
        let mut index = 0;
        while index < pending_axioms.len() {
            if let Some((name, range)) = pending_axioms[index].datatype_definition(&datatypes) {
                let (name, range) = (name.to_owned(), range.clone());
                let axiom = pending_axioms.swap_remove(index);
                datatypes.insert(name.clone());
                datatype_axioms.push((
                    axiom.provenance,
                    vec![axiom_component(
                        range.canonical(),
                        SchemaExpressionOutcome::Approximated,
                        DATATYPE_DEFINITION_REASON,
                    )],
                ));
                datatype_definitions.entry(name).or_insert(range);
            } else {
                index += 1;
            }
        }
        if datatypes.len() == known {
            break;
        }
    }
    for (left, right) in named_equivalences {
        explicit_classes.insert(left.clone());
        explicit_classes.insert(right.clone());
        equivalent_class_relations.push((left, right));
    }
    pending_axioms.sort_by(|left, right| left.provenance.cmp(&right.provenance));
    // A named property's inverse may itself be named (`made owl:inverseOf
    // maker`, or a symmetric property): a restriction on `inverse(made)` is a
    // restriction on `maker`.
    let inverse_names = named_inverses(&property_relations, &symmetric);
    if !inverse_names.is_empty() {
        for axiom in &mut pending_axioms {
            axiom.subject.resolve_inverses(&inverse_names);
            axiom.object.resolve_inverses(&inverse_names);
        }
    }
    let mut class_axioms: Vec<ClassAxiom> = Vec::with_capacity(pending_axioms.len());
    for axiom in pending_axioms {
        let checked = refuse_data_range_as_class(&axiom.subject, &axiom.subject_term)
            .and_then(|()| refuse_data_range_as_class(&axiom.object, &axiom.object_term));
        match checked {
            Ok(()) => {}
            Err(_) if axiom.lenient => {
                datatype_axioms.push((
                    axiom.provenance,
                    vec![axiom_component(
                        ANONYMOUS_INDIVIDUAL.to_owned(),
                        SchemaExpressionOutcome::Unrepresented,
                        MALFORMED_REASON,
                    )],
                ));
                continue;
            }
            Err(error) => return Err(error),
        }
        let mut classified = ClassAxiom::classify(
            &axiom.subject,
            &axiom.object,
            axiom.equivalent,
            axiom.provenance,
        );
        classified.lenient = axiom.lenient;
        class_axioms.push(classified);
    }
    datatype_axioms.extend(other_axioms);
    datatype_axioms.sort();

    globalize_thing_universals(&mut class_axioms, &mut properties)?;

    propagate_property_facts(&mut properties, &property_relations)?;
    // A property whose range contradicts its declared kind (an
    // owl:ObjectProperty over xsd:string, an owl:DatatypeProperty over a class)
    // is read by the OWL 2 Full (RDF-Based) Semantics (§5.3), not refused: its
    // values are of the range's kind, and the reading is an approximation.
    // So is a restriction whose filler or value is of the other kind: a
    // literal `owl:hasValue` on an object property is `∃p.{v}`. Every
    // property's value is a node or a literal.
    existential_domain_edges(
        &class_axioms,
        &properties,
        &datatypes,
        &mut subclass_relations,
        &mut explicit_classes,
    );

    let class_names = |expression: &OntologyExpression, out: &mut BTreeSet<String>| {
        let mut mentioned = BTreeSet::new();
        expression.mentioned_names(&mut mentioned);
        out.extend(
            mentioned
                .into_iter()
                .filter(|iri| !is_datatype(iri, &datatypes)),
        );
    };
    for facts in properties.values() {
        for domain in &facts.domains {
            domain.expression.named_members(&mut explicit_classes);
            // A named skeleton's names are its members, inserted just above.
            if !domain.expression.is_named_skeleton() {
                class_names(&domain.expression, &mut explicit_classes);
            }
        }
        let kind = facts.kind();
        if matches!(
            kind,
            OntologyPropertyKind::Object | OntologyPropertyKind::Generic
        ) {
            for range in &facts.ranges {
                class_names(&range.expression, &mut explicit_classes);
            }
        }
    }
    for axiom in &class_axioms {
        for (carrier, conjuncts) in &axiom.carriers {
            explicit_classes.insert(carrier.clone());
            for conjunct in conjuncts {
                class_names(conjunct, &mut explicit_classes);
            }
        }
        for (child, parent) in axiom.edges() {
            subclass_relations.push((child.to_owned(), parent.to_owned()));
        }
    }
    explicit_classes.extend(shape_classes.keys().cloned());
    let supertypes = class_supertypes(
        &explicit_classes,
        &subclass_relations,
        &equivalent_class_relations,
    )?;
    // A class with an anonymous superclass no literal is in (¬rdfs:Literal),
    // or below a class disjoint with rdfs:Literal, is disjoint with it too.
    for axiom in &class_axioms {
        for (carrier, conjuncts) in &axiom.carriers {
            if conjuncts
                .iter()
                .any(OntologyExpression::excludes_literals_by_form)
            {
                literal_disjoint.insert(carrier.clone());
            }
        }
    }
    let literal_disjoint: BTreeSet<String> = supertypes
        .iter()
        .filter(|(class, above)| {
            literal_disjoint.contains(class.as_str())
                || above
                    .iter()
                    .any(|ancestor| literal_disjoint.contains(ancestor))
        })
        .map(|(class, _)| class.clone())
        .chain(literal_disjoint.iter().cloned())
        .collect();

    assemble_surface(
        request,
        properties,
        &shape_classes,
        explicit_classes,
        DatatypeFacts {
            declared: datatypes,
            prior: declared_datatypes,
            definitions: datatype_definitions,
            axioms: datatype_axioms,
            literal_disjoint,
        },
        &supertypes,
        &class_axioms,
        form,
        purpose,
    )
}

/// The request's datatypes: every declared or defined one, each definition's
/// data range, and the anonymous definition axioms for the manifest.
struct DatatypeFacts {
    /// Every declared or defined datatype.
    declared: BTreeSet<String>,
    /// The declared datatypes alone, which an object property's range may
    /// name as a literal (see `is_prior_datatype`).
    prior: BTreeSet<String>,
    definitions: BTreeMap<String, OntologyExpression>,
    /// Axioms reported on the axiom itself rather than on a class: datatype
    /// definitions, disjointness, and class assertions.
    axioms: Vec<AxiomLevel>,
    /// The named classes no literal is in: declared disjoint with
    /// `rdfs:Literal`, below `¬rdfs:Literal`, or below such a class.
    literal_disjoint: BTreeSet<String>,
}

/// One axiom the manifest reports with axiom-level components only.
type AxiomLevel = (SchemaCoverageProvenance, Vec<SchemaExpressionComponent>);

fn axiom_component(
    expression: String,
    outcome: SchemaExpressionOutcome,
    reason: &str,
) -> SchemaExpressionComponent {
    SchemaExpressionComponent {
        expression,
        property_iri: None,
        outcome,
        reason: reason.to_owned(),
    }
}

/// Each named property whose inverse is also named: `inverse(p) = q` for every
/// `p owl:inverseOf q` (either way round, through `owl:equivalentProperty`
/// too) and `inverse(p) = p` for a symmetric `p`. The smallest IRI wins where
/// several are named.
fn named_inverses(
    relations: &[PropertyRelation],
    symmetric: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut candidates: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for property in symmetric {
        candidates.entry(property).or_default().insert(property);
    }
    for relation in relations {
        if matches!(relation.kind, PropertyRelationKind::Equivalent)
            && relation.left.is_inverse() != relation.right.is_inverse()
        {
            let (left, right) = (relation.left.iri(), relation.right.iri());
            candidates.entry(left).or_default().insert(right);
            candidates.entry(right).or_default().insert(left);
        }
    }
    candidates
        .into_iter()
        .filter_map(|(property, inverses)| {
            inverses
                .first()
                .map(|inverse| (property.to_owned(), (*inverse).to_owned()))
        })
        .collect()
}

/// A universal restriction asserted of `owl:Thing` holds of every individual:
/// `owl:Thing ⊑ ∀p.F` is `p`'s range `F`, and `owl:Thing ⊑ ∀inverse(p).F` its
/// domain. Each is moved onto the property, propagated with its other
/// ranges and domains, and reported on the axiom.
fn globalize_thing_universals(
    class_axioms: &mut [ClassAxiom],
    properties: &mut BTreeMap<String, PropertyFacts>,
) -> Result<(), SchemaCompileError> {
    for axiom in class_axioms {
        let ClassAxiom {
            provenance,
            carriers,
            uncarried,
            ..
        } = axiom;
        for (carrier, conjuncts) in carriers.iter_mut() {
            if carrier != OWL_THING {
                continue;
            }
            let mut kept = Vec::with_capacity(conjuncts.len());
            for conjunct in std::mem::take(conjuncts) {
                let OntologyExpression::Restriction(RestrictedProperty::One(property), restriction) =
                    &conjunct
                else {
                    kept.push(conjunct);
                    continue;
                };
                let Restriction::AllValues(filler) = restriction.as_ref() else {
                    kept.push(conjunct);
                    continue;
                };
                let facts = property_entry(properties, property.iri());
                let sourced = SourcedExpression {
                    expression: filler.clone(),
                    provenance: provenance.clone(),
                };
                facts.provenance.insert(provenance.clone());
                let reason = if property.is_inverse() {
                    facts.domains.insert(sourced);
                    THING_INVERSE_RANGE_REASON
                } else {
                    facts.ranges.insert(sourced);
                    THING_RANGE_REASON
                };
                uncarried.push(SchemaExpressionComponent {
                    expression: conjunct.canonical(),
                    property_iri: Some(property.iri().to_owned()),
                    outcome: SchemaExpressionOutcome::Projected,
                    reason: reason.to_owned(),
                });
            }
            *conjuncts = kept;
        }
        uncarried.sort();
        uncarried.dedup();
    }
    Ok(())
}

/// A class that a restriction requires a value of is within the restricted
/// property's domain (OWL 2 Direct Semantics: `C ⊑ ∃p.X` and `dom(p) = D`
/// entail `C ⊑ D`), and, through an inverse, within its range. Each named
/// class of such a domain becomes a superclass in the hierarchy, so the other
/// properties of that domain reach the class too.
fn existential_domain_edges(
    class_axioms: &[ClassAxiom],
    properties: &BTreeMap<String, PropertyFacts>,
    datatypes: &BTreeSet<String>,
    subclass_relations: &mut Vec<(String, String)>,
    explicit_classes: &mut BTreeSet<String>,
) {
    for axiom in class_axioms {
        for (carrier, conjuncts) in &axiom.carriers {
            if carrier == OWL_THING {
                continue;
            }
            for conjunct in conjuncts {
                let OntologyExpression::Restriction(RestrictedProperty::One(property), restriction) =
                    conjunct
                else {
                    continue;
                };
                if !restriction.is_existential() {
                    continue;
                }
                let Some(facts) = properties.get(property.iri()) else {
                    continue;
                };
                let scopes = if property.is_inverse() {
                    &facts.ranges
                } else {
                    &facts.domains
                };
                for scope in scopes {
                    for part in scope.expression.conjuncts() {
                        if let OntologyExpression::Named(class) = part
                            && class != carrier
                            && !is_datatype(class, datatypes)
                        {
                            explicit_classes.insert(class.clone());
                            subclass_relations.push((carrier.clone(), class.clone()));
                        }
                    }
                }
            }
        }
    }
}

/// The predicates that make an IRI subject a class constructor.
fn is_construct_predicate(predicate: &str) -> bool {
    // Every constructor predicate is in the OWL namespace: one prefix test
    // settles the rows of an ontology without constructors.
    predicate.starts_with(OWL_NS)
        && ([
            OWL_UNION_OF,
            OWL_INTERSECTION_OF,
            OWL_COMPLEMENT_OF,
            OWL_ONE_OF,
            OWL_ON_PROPERTY,
            OWL_ON_PROPERTIES,
            OWL_ON_CLASS,
            OWL_ON_DATA_RANGE,
            OWL_ON_DATATYPE,
            OWL_WITH_RESTRICTIONS,
            OWL_DATATYPE_COMPLEMENT_OF,
        ]
        .contains(&predicate)
            || RESTRICTION_FACETS
                .iter()
                .any(|(facet, _)| *facet == predicate))
}

/// The rendering of an axiom side in a malformed axiom's provenance: a named
/// subject bare, a named object in angle brackets, anything anonymous as
/// `[]` (a blank-node label is local to one parse, and would make the report
/// change with triple order).
fn malformed_axiom(row: &TripleRow) -> AxiomLevel {
    let subject =
        named_iri(&row.subject).map_or_else(|| ANONYMOUS_INDIVIDUAL.to_owned(), str::to_owned);
    let object = match &row.object {
        Term::NamedNode(node) => format!("<{}>", node.as_str()),
        Term::Literal(_) => row.object_key.clone(),
        _ => ANONYMOUS_INDIVIDUAL.to_owned(),
    };
    (
        SchemaCoverageProvenance {
            subject,
            predicate: row.predicate.clone(),
            object,
        },
        vec![axiom_component(
            ANONYMOUS_INDIVIDUAL.to_owned(),
            SchemaExpressionOutcome::Unrepresented,
            MALFORMED_REASON,
        )],
    )
}

/// `owl:disjointWith` with an anonymous side.
fn disjoint_axiom(
    reader: &mut ExpressionReader<'_>,
    row: &TripleRow,
) -> Result<Option<AxiomLevel>, SchemaCompileError> {
    if named_iri(&row.subject).is_some() && named_iri(&row.object).is_some() {
        return Ok(None);
    }
    let subject = reader.expression(&row.subject, 0)?;
    let object = reader.expression(&row.object, 0)?;
    refuse_data_range_as_class(&subject, &row.subject)?;
    refuse_data_range_as_class(&object, &row.object)?;
    let components = [&subject, &object]
        .into_iter()
        .filter(|side| !matches!(side, OntologyExpression::Named(_)))
        .map(|side| {
            axiom_component(
                side.canonical(),
                SchemaExpressionOutcome::Unrepresented,
                DISJOINT_REASON,
            )
        })
        .collect();
    Ok(Some((
        SchemaCoverageProvenance {
            subject: subject.provenance_subject(),
            predicate: row.predicate.clone(),
            object: object.canonical(),
        },
        components,
    )))
}

fn render_members(members: &[OntologyExpression]) -> String {
    let mut rendered = String::from("members(");
    for (index, member) in members.iter().enumerate() {
        if index > 0 {
            rendered.push(',');
        }
        member.write_canonical(&mut rendered);
    }
    rendered.push(')');
    rendered
}

/// `owl:disjointUnionOf`, or the `owl:members` of an `owl:AllDisjointClasses`,
/// with an anonymous member.
fn members_axiom(
    reader: &mut ExpressionReader<'_>,
    row: &TripleRow,
) -> Result<Option<AxiomLevel>, SchemaCompileError> {
    let owner = row.subject.to_string();
    let mut members = Vec::new();
    for item in reader.list_items(&row.object, &owner)? {
        let member = reader.expression(&item, 1)?;
        refuse_data_range_as_class(&member, &item)?;
        members.push(member);
    }
    if members
        .iter()
        .all(|member| matches!(member, OntologyExpression::Named(_)))
    {
        return Ok(None);
    }
    let reason = if row.predicate == OWL_MEMBERS {
        DISJOINT_REASON
    } else {
        DISJOINT_UNION_REASON
    };
    let components = members
        .iter()
        .filter(|member| !matches!(member, OntologyExpression::Named(_)))
        .map(|member| {
            axiom_component(
                member.canonical(),
                SchemaExpressionOutcome::Unrepresented,
                reason,
            )
        })
        .collect();
    Ok(Some((
        SchemaCoverageProvenance {
            subject: named_iri(&row.subject)
                .map_or_else(|| ANONYMOUS_INDIVIDUAL.to_owned(), str::to_owned),
            predicate: row.predicate.clone(),
            object: render_members(&members),
        },
        components,
    )))
}

/// `owl:hasKey` on an anonymous class expression.
fn has_key_axiom(
    reader: &mut ExpressionReader<'_>,
    row: &TripleRow,
) -> Result<AxiomLevel, SchemaCompileError> {
    let class = reader.expression(&row.subject, 0)?;
    refuse_data_range_as_class(&class, &row.subject)?;
    let owner = class.canonical();
    let mut keys = Vec::new();
    for item in reader.list_items(&row.object, &owner)? {
        keys.push(PropertyExpression::Named(
            named_iri(&item)
                .ok_or_else(|| SchemaCompileError::InvalidOntology {
                    subject: owner.clone(),
                    reason: "owl:hasKey members must be property IRIs".to_owned(),
                })?
                .to_owned(),
        ));
    }
    let mut rendered = String::from("keys(");
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            rendered.push(',');
        }
        key.write_canonical(&mut rendered);
    }
    rendered.push(')');
    Ok((
        SchemaCoverageProvenance {
            subject: owner.clone(),
            predicate: row.predicate.clone(),
            object: rendered,
        },
        vec![axiom_component(
            owner,
            SchemaExpressionOutcome::Unrepresented,
            HAS_KEY_REASON,
        )],
    ))
}

/// A class assertion `x a [ … ]` whose class is anonymous.
fn class_assertion_axiom(
    reader: &mut ExpressionReader<'_>,
    row: &TripleRow,
) -> Result<AxiomLevel, SchemaCompileError> {
    // A class assertion whose class is anonymous types an individual; a
    // developer schema describes classes.
    let subject =
        named_iri(&row.subject).map_or_else(|| ANONYMOUS_INDIVIDUAL.to_owned(), str::to_owned);
    let component = if reader.declares_construct(&row.object) {
        let class = reader.expression(&row.object, 0)?;
        refuse_data_range_as_class(&class, &row.object)?;
        axiom_component(
            class.canonical(),
            SchemaExpressionOutcome::Excluded,
            CLASS_ASSERTION_REASON,
        )
    } else {
        axiom_component(
            ANONYMOUS_INDIVIDUAL.to_owned(),
            SchemaExpressionOutcome::Unrepresented,
            NOT_A_CLASS_EXPRESSION_REASON,
        )
    };
    Ok((
        SchemaCoverageProvenance {
            subject,
            predicate: row.predicate.clone(),
            object: component.expression.clone(),
        },
        vec![component],
    ))
}

fn dataset_rows(dataset: &RdfDataset) -> Vec<TripleRow> {
    native_quads(dataset, None, None, None, GraphFilter::AnyGraph)
        .into_iter()
        .map(|(subject, predicate, object)| {
            let subject_key = subject.to_string();
            let object_key = object.to_string();
            TripleRow {
                subject,
                subject_key,
                predicate: predicate.into_string(),
                object,
                object_key,
            }
        })
        .collect()
}

fn named_iri(term: &Term) -> Option<&str> {
    match term {
        Term::NamedNode(node) => Some(node.as_str()),
        _ => None,
    }
}

fn property_entry<'a>(
    properties: &'a mut BTreeMap<String, PropertyFacts>,
    iri: &str,
) -> &'a mut PropertyFacts {
    properties.entry(iri.to_owned()).or_default()
}

fn axiom_provenance(subject: &str, predicate: &str, object_iri: &str) -> SchemaCoverageProvenance {
    SchemaCoverageProvenance {
        subject: subject.to_owned(),
        predicate: predicate.to_owned(),
        object: format!("<{object_iri}>"),
    }
}

/// A native target cannot represent an overflowing exact input-derived count.
fn input_count(resource: &'static str, count: Option<usize>) -> Result<usize, SchemaCompileError> {
    count.ok_or(SchemaCompileError::SizeOverflow { resource })
}

fn enforce_limit(
    resource: &'static str,
    observed: usize,
    limit: usize,
) -> Result<(), SchemaCompileError> {
    if observed > limit {
        Err(SchemaCompileError::LimitExceeded {
            resource,
            limit,
            observed,
        })
    } else {
        Ok(())
    }
}

/// The distinct provenance records one property's cells reference.
struct PropertyProvenance<'a> {
    /// The property's own record: every cell no restriction owner adds to.
    base: SchemaProvenanceId,
    /// The record of each distinct list of restriction owners.
    owned: BTreeMap<&'a [&'a str], SchemaProvenanceId>,
}

impl PropertyProvenance<'_> {
    /// The record a cell whose class references `owners` carries.
    fn record_for(&self, owners: &[&str]) -> SchemaProvenanceId {
        if owners.is_empty() {
            return self.base;
        }
        // INVARIANT: `plan_coverage` interned a record for the owners of every
        // eligible class before any cell was built, and a cell's owners are
        // read from the same facts.
        *self
            .owned
            .get(owners)
            .expect("every distinct owner list has an interned record")
    }
}

/// The property's own provenance: its declarations, domains, ranges and
/// functionality axioms, canonically sorted and distinct.
fn base_provenance(facts: &PropertyFacts) -> Vec<SchemaCoverageProvenance> {
    facts
        .provenance
        .iter()
        .chain(facts.domains.iter().map(|domain| &domain.provenance))
        .chain(facts.ranges.iter().map(|range| &range.provenance))
        .chain(facts.functional.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The provenance of a cell whose class references restriction `owners`: the
/// property's own, then each owner's restriction axioms, sorted and distinct.
/// Provenance grows with the restrictions, not with the depth.
fn owned_provenance(
    base: &[SchemaCoverageProvenance],
    owners: &[&str],
    property_iri: &str,
    class_facts: &BTreeMap<&str, ClassExpressionFacts<'_>>,
    class_axioms: &[ClassAxiom],
) -> Vec<SchemaCoverageProvenance> {
    let mut provenance = base.to_vec();
    for &owner in owners {
        if let Some(owned) = class_facts
            .get(owner)
            .and_then(|facts| facts.owned_restrictions.get(property_iri))
        {
            provenance.extend(
                owned
                    .iter()
                    .map(|&(axiom, _)| class_axioms[axiom].provenance.clone()),
            );
        }
    }
    provenance.sort();
    provenance.dedup();
    provenance
}

/// The most frequent decision, the smallest among equals, or `None` for no
/// cell at all.
fn most_common_decision(decisions: &[SchemaCoverageDecision]) -> Option<SchemaCoverageDecision> {
    let mut counts: BTreeMap<SchemaCoverageDecision, usize> = BTreeMap::new();
    for decision in decisions {
        *counts.entry(*decision).or_default() += 1;
    }
    let mut best: Option<(SchemaCoverageDecision, usize)> = None;
    for (decision, count) in counts {
        if best.is_none_or(|(_, most)| count > most) {
            best = Some((decision, count));
        }
    }
    best.map(|(decision, _)| decision)
}

/// The most bytes the nodes of a `BTreeMap` or `BTreeSet` of `entries` entries,
/// each `entry_size` bytes inline, can hold. A node holds at most eleven
/// entries and every node but the root holds at least five, so there are at
/// most `entries / 5 + 1` leaves; the internal nodes above them number at most
/// a fifth of the leaves plus one per level, and an internal node also holds
/// twelve child pointers. An empty collection allocates nothing.
fn btree_node_bytes(entries: usize, entry_size: usize) -> usize {
    if entries == 0 {
        return 0;
    }
    let leaf = entry_size.saturating_mul(11).saturating_add(16);
    let internal = leaf.saturating_add(12 * size_of::<usize>());
    let leaves = entries / 5 + 1;
    let internals = if leaves > 1 { leaves / 5 + 12 } else { 0 };
    leaves
        .saturating_mul(leaf)
        .saturating_add(internals.saturating_mul(internal))
}

/// Intern every provenance record the cells reference, count the cells, and
/// refuse a build whose coverage relation exceeds the caller's memory limit,
/// all before any cell, row or per-property vector is allocated.
///
/// The size is a conservative count of what the relation's build allocates for
/// the requested form: the cells, the provenance they hold, the property
/// definitions an ontology-complete build admits (with the node capacity of
/// the maps that hold them), the status map and the report rows. Under
/// [`CoverageForm::Dense`] each row is a [`SchemaClassPropertyCoverage`] with
/// its own class IRI and its own copy of its provenance, and under the other
/// forms each cell is one [`SchemaCoverageDecision`] referencing the shared
/// records.
#[allow(
    clippy::too_many_arguments,
    reason = "the facts the size of one relation is read from, passed as borrowed views"
)]
fn plan_coverage<'a>(
    request: &SchemaCompileRequest<'_>,
    form: CoverageForm,
    properties: &BTreeMap<String, PropertyFacts>,
    datatypes: &BTreeSet<String>,
    prior_datatypes: &BTreeSet<String>,
    eligible_classes: &[String],
    class_facts_by_index: &[Option<&'a ClassExpressionFacts<'a>>],
    external_shaped_classes: &[&str],
    shape_classes: &BTreeMap<String, ShapeClassInfo>,
    class_facts: &'a BTreeMap<&str, ClassExpressionFacts<'a>>,
    class_axioms: &[ClassAxiom],
) -> Result<
    (
        ProvenanceTable,
        Vec<PropertyProvenance<'a>>,
        RelationFootprint,
    ),
    SchemaCompileError,
> {
    let mut table = ProvenanceTable::default();
    let mut plans = Vec::new();
    plans
        .try_reserve_exact(properties.len())
        .map_err(|_| SchemaCompileError::SizeOverflow {
            resource: "coverage provenance plans",
        })?;
    let mut external_cells = 0_usize;
    let mut external_iri_bytes = 0_usize;
    let mut cell_provenance_bytes = 0_usize;
    let mut definition_bytes = 0_usize;
    let mut status_entries = 0_usize;
    let mut status_bytes = 0_usize;
    let mut report_property_bytes = 0_usize;
    // Only an ontology-complete build admits an unshaped property into a class
    // definition; a shaped-only build allocates no property definition.
    let defines = request.mode() == SchemaSurfaceMode::OntologyComplete;
    for (property_iri, facts) in properties {
        // What each cell's property definition holds, for every cell as if it
        // were included: its key and IRI, its ranges, the datatypes named in
        // them, and below, its restrictions and owner names. The entry slots
        // of a class's property map are counted as map nodes after the loop.
        let (property_definition_bytes, property_report_bytes) = {
            let ranges_bytes = facts.ranges.iter().try_fold(0_usize, |sum, range| {
                input_count(
                    "coverage definition bytes",
                    sum.checked_add(range.expression.clone_bytes()),
                )
            })?;
            let mut named = BTreeSet::new();
            for range in &facts.ranges {
                range.expression.named_members(&mut named);
            }
            if facts.kind() == OntologyPropertyKind::Object {
                named.retain(|iri| prior_datatypes.contains(iri));
            } else {
                named.retain(|iri| datatypes.contains(iri));
            }
            // A non-empty set allocates at least one node, whatever its size.
            let datatype_bytes = if named.is_empty() {
                0
            } else {
                named.iter().fold(
                    btree_node_bytes(named.len(), size_of::<String>()),
                    |sum, iri| sum.saturating_add(iri.len()),
                )
            };
            let definition = if defines {
                input_count(
                    "coverage definition bytes",
                    property_iri
                        .len()
                        .saturating_mul(2)
                        .checked_add(ranges_bytes)
                        .and_then(|bytes| bytes.checked_add(datatype_bytes)),
                )?
            } else {
                0
            };
            let declarations = facts.declarations.iter().fold(0_usize, |sum, declaration| {
                sum.saturating_add(size_of::<String>() + declaration.len())
            });
            let report = if form == CoverageForm::Relation {
                0
            } else {
                size_of::<SchemaPropertyCoverage>()
                    .max(size_of::<SchemaSparsePropertyCoverage>())
                    .saturating_add(property_iri.len())
                    .saturating_add(declarations)
                    .saturating_add(size_of::<SchemaCoverageStatus>() * 8)
            };
            (definition, report)
        };
        report_property_bytes = input_count(
            "coverage report row bytes",
            report_property_bytes.checked_add(property_report_bytes),
        )?;
        // One property template per property clones the definition once more.
        definition_bytes = input_count(
            "coverage definition bytes",
            definition_bytes.checked_add(property_definition_bytes),
        )?;
        let base_record = base_provenance(facts);
        let base = table.intern(base_record.clone())?;
        let mut owned: BTreeMap<&[&str], SchemaProvenanceId> = BTreeMap::new();
        for (class_index, expressions) in class_facts_by_index.iter().enumerate() {
            let owners: &[&str] = expressions
                .and_then(|expressions| expressions.restriction_owners.get(property_iri.as_str()))
                .map_or(&[], Vec::as_slice);
            let id = if owners.is_empty() {
                base
            } else if let Some(&id) = owned.get(owners) {
                id
            } else {
                let id = table.intern(owned_provenance(
                    &base_record,
                    owners,
                    property_iri,
                    class_facts,
                    class_axioms,
                ))?;
                owned.insert(owners, id);
                id
            };
            cell_provenance_bytes = input_count(
                "coverage provenance bytes",
                cell_provenance_bytes.checked_add(table.record_bytes(id)),
            )?;
            if defines {
                let owners_bytes = owners.iter().fold(0_usize, |sum, owner| {
                    sum.saturating_add(size_of::<String>() + owner.len())
                });
                let restrictions_bytes = expressions
                    .and_then(|expressions| expressions.restrictions.get(property_iri.as_str()))
                    .map_or(0_usize, |set| {
                        set.iter().fold(0_usize, |sum, restriction| {
                            sum.saturating_add(size_of::<Restriction>())
                                .saturating_add(restriction.clone_bytes())
                        })
                    });
                definition_bytes = input_count(
                    "coverage definition bytes",
                    definition_bytes
                        .checked_add(property_definition_bytes)
                        .and_then(|bytes| bytes.checked_add(owners_bytes))
                        .and_then(|bytes| bytes.checked_add(restrictions_bytes)),
                )?;
            }
            // A class that mentions the property in an anonymous expression
            // keeps its status under the pair of names.
            if expressions
                .is_some_and(|expressions| expressions.mentioned.contains(property_iri.as_str()))
            {
                status_entries =
                    input_count("coverage status entries", status_entries.checked_add(1))?;
                status_bytes = input_count(
                    "coverage status bytes",
                    status_bytes
                        .checked_add(property_iri.len())
                        .and_then(|bytes| bytes.checked_add(eligible_classes[class_index].len())),
                )?;
            }
        }
        for &class_iri in external_shaped_classes {
            if shape_classes[class_iri]
                .direct_properties
                .contains(property_iri)
            {
                external_cells =
                    input_count("external shaped cells", external_cells.checked_add(1))?;
                external_iri_bytes = input_count(
                    "coverage class IRI bytes",
                    external_iri_bytes.checked_add(class_iri.len()),
                )?;
                cell_provenance_bytes = input_count(
                    "coverage provenance bytes",
                    cell_provenance_bytes.checked_add(table.record_bytes(base)),
                )?;
            }
        }
        plans.push(PropertyProvenance { base, owned });
    }

    let cells = input_count(
        "class/property coverage cells",
        properties
            .len()
            .checked_mul(eligible_classes.len())
            .and_then(|cells| cells.checked_add(external_cells)),
    )?;
    let eligible_iri_bytes = eligible_classes.iter().try_fold(0_usize, |sum, class| {
        input_count("coverage class IRI bytes", sum.checked_add(class.len()))
    })?;
    let (cell_bytes, provenance_bytes) = match form {
        CoverageForm::Dense => {
            let rows = input_count(
                "coverage report row bytes",
                cells.checked_mul(size_of::<SchemaClassPropertyCoverage>()),
            )?;
            let iris = input_count(
                "coverage class IRI bytes",
                properties
                    .len()
                    .checked_mul(eligible_iri_bytes)
                    .and_then(|bytes| bytes.checked_add(external_iri_bytes)),
            )?;
            (
                input_count("coverage report row bytes", rows.checked_add(iris))?,
                input_count(
                    "coverage provenance bytes",
                    cell_provenance_bytes.checked_add(table.bytes),
                )?,
            )
        }
        CoverageForm::Sparse | CoverageForm::Relation => (
            input_count(
                "coverage relation cell bytes",
                cells.checked_mul(size_of::<SchemaCoverageDecision>()),
            )?,
            table.bytes,
        ),
    };
    // The property map of each class and the template map are B-trees of
    // `(String, SurfaceProperty)`; the status map is a B-tree of name pairs.
    let definition_nodes = if defines {
        let entry = size_of::<(String, SurfaceProperty)>();
        btree_node_bytes(properties.len(), entry)
            .saturating_mul(eligible_classes.len())
            .saturating_add(btree_node_bytes(properties.len(), entry))
    } else {
        0
    };
    let status_nodes = if status_entries == 0 {
        0
    } else {
        btree_node_bytes(
            status_entries,
            size_of::<((String, String), SchemaCoverageStatus)>(),
        )
    };
    // The sparse form keeps an exception row for every cell in the worst case
    // (a row vector grows to twice its length) and a second copy of the
    // provenance table and class list beside the relation's own.
    let sparse_bytes = if form == CoverageForm::Sparse {
        let rows = cells
            .saturating_mul(size_of::<SchemaSparseClassCoverage>())
            .saturating_mul(2);
        let iris = properties
            .len()
            .saturating_mul(eligible_iri_bytes)
            .saturating_add(external_iri_bytes);
        let classes = eligible_classes
            .len()
            .saturating_mul(size_of::<SchemaCoverageClass>())
            .saturating_add(eligible_iri_bytes);
        rows.saturating_add(iris)
            .saturating_add(classes)
            .saturating_add(table.bytes)
            .saturating_add(
                table
                    .records
                    .len()
                    .saturating_mul(size_of::<Vec<SchemaCoverageProvenance>>()),
            )
    } else {
        0
    };
    // Each distinct record also holds its vector header, size and order slot.
    let table_overhead = table.records.len().saturating_mul(
        2 * (size_of::<Vec<SchemaCoverageProvenance>>()
            + size_of::<usize>()
            + size_of::<SchemaProvenanceId>()),
    );
    let fixed = input_count(
        "coverage relation bytes",
        cell_bytes
            .checked_add(definition_bytes)
            .and_then(|bytes| bytes.checked_add(definition_nodes))
            .and_then(|bytes| bytes.checked_add(status_bytes))
            .and_then(|bytes| bytes.checked_add(status_nodes))
            .and_then(|bytes| bytes.checked_add(report_property_bytes))
            .and_then(|bytes| bytes.checked_add(sparse_bytes))
            .and_then(|bytes| bytes.checked_add(table_overhead)),
    )?;
    let required = input_count(
        "coverage relation bytes",
        fixed.checked_add(provenance_bytes),
    )?;
    let relation = RelationFootprint {
        required,
        cells,
        provenance_bytes,
    };
    if let Some(limit) = request.coverage_memory_limit() {
        relation.enforce(limit, 0)?;
    }
    Ok((table, plans, relation))
}

fn shape_class_info(
    shapes: &crate::shapes::Shapes,
) -> Result<BTreeMap<String, ShapeClassInfo>, SchemaCompileError> {
    let mut classes = BTreeMap::new();
    visit_class_shape_roots(shapes, |class, shape, model, _| {
        merge_shape_info(
            classes.entry(class.to_owned()).or_default(),
            shape,
            class,
            model,
        )
    })?;
    Ok(classes)
}

pub(crate) fn visit_class_shape_roots<'a, E: From<SchemaCompileError>>(
    shapes: &'a crate::shapes::Shapes,
    mut visit: impl FnMut(&'a str, &'a Shape, &'a crate::shapes::ModelOwner, bool) -> Result<(), E>,
) -> Result<(), E> {
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        let model = shape.owner.as_deref().unwrap_or(&shapes.owner);
        let body = shape
            .resolved_in(Some(model))
            .map_err(|error| SchemaCompileError::Materialization(error.into()))?;
        if body.deactivated {
            continue;
        }
        for target in &shape.targets {
            let class = match target {
                Target::Class(node) => Some(node.as_str()),
                Target::ImplicitClass(Term::NamedNode(node)) => Some(node.as_str()),
                _ => None,
            };
            if let Some(class) = class {
                visit(class, body, model, shape.deactivated_when.is_empty())?;
            }
        }
    }
    Ok(())
}

fn merge_shape_info(
    info: &mut ShapeClassInfo,
    shape: &Shape,
    class: &str,
    model: &crate::shapes::ModelOwner,
) -> Result<(), SchemaCompileError> {
    visit_shape_bodies(shape, model, true, |body| {
        if body.first_visit {
            merge_shape_body_info(info, body.shape, class, body.model)?;
        }
        Ok(())
    })
}

pub(crate) struct ShapeBody<'a> {
    pub(crate) shape: &'a Shape,
    pub(crate) model: &'a crate::shapes::ModelOwner,
    pub(crate) unconditional: bool,
    first_visit: bool,
}

pub(crate) fn constraint_is_unconditional(
    annotations: &[crate::shapes::ConstraintAnnotation],
    index: usize,
) -> bool {
    crate::shapes::annotation_for(
        annotations,
        crate::shapes::AnnotatedConstraint::Constraint(index),
    )
    .is_none_or(|annotation| annotation.deactivated_when.is_empty())
}

pub(crate) fn visit_shape_bodies<'a, E: From<SchemaCompileError>>(
    shape: &'a Shape,
    model: &'a crate::shapes::ModelOwner,
    unconditional: bool,
    mut visit: impl FnMut(ShapeBody<'a>) -> Result<(), E>,
) -> Result<(), E> {
    let mut pending = purrdf_lex::walk::WorkList::<_, 16>::new();
    let mut seen = purrdf_core::SmallVec::<[((usize, usize), bool); 16]>::new();
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
    let storage = |error| {
        SchemaCompileError::Materialization(crate::PreparationRefusal::Storage(error).into())
    };
    pending
        .try_push_admitted((shape, model, unconditional), &mut memory)
        .map_err(storage)?;
    while let Some((shape, model, unconditional)) = pending.pop() {
        if shape.deactivated {
            continue;
        }
        let model = shape.owner.as_deref().unwrap_or(model);
        let identity = (
            std::ptr::from_ref(model).addr(),
            std::ptr::from_ref(shape).addr(),
        );
        let unconditional = unconditional
            && shape.deactivated_when.is_empty()
            && model.shape_conditions(shape).is_empty();
        let first_visit = if let Some((_, was_unconditional)) =
            seen.iter_mut().find(|(seen, _)| *seen == identity)
        {
            if *was_unconditional || !unconditional {
                continue;
            }
            // A later unconditional path can strengthen storage inference.
            *was_unconditional = true;
            false
        } else {
            seen.push_with_memory((identity, unconditional), &mut memory)
                .map_err(storage)?;
            true
        };
        visit(ShapeBody {
            shape,
            model,
            unconditional,
            first_visit,
        })?;
        for (index, constraint) in shape.constraints.iter().enumerate().rev() {
            if let Constraint::Reference(target) = constraint {
                let definition = model
                    .definition_required(target)
                    .map_err(|error| SchemaCompileError::Materialization(error.into()))?;
                let unconditional = unconditional
                    && constraint_is_unconditional(&shape.constraint_annotations, index);
                pending
                    .try_push_admitted((definition, model, unconditional), &mut memory)
                    .map_err(storage)?;
            }
        }
    }
    Ok(())
}

fn merge_shape_body_info(
    info: &mut ShapeClassInfo,
    shape: &Shape,
    class: &str,
    model: &crate::shapes::ModelOwner,
) -> Result<(), SchemaCompileError> {
    let mut permitted_paths = BTreeSet::new();
    for view in shape.properties_in(Some(model)) {
        let view = view.map_err(|error| SchemaCompileError::Materialization(error.into()))?;
        if let Path::Predicate(predicate) = &view.property.path {
            // Closedness reads syntactic paths even on deactivated edges.
            permitted_paths.insert(predicate.as_str().to_owned());
            if !view.deactivated() {
                info.direct_properties.insert(predicate.as_str().to_owned());
                if crate::json_schema::property_excludes_xml(view, Some(model))? {
                    info.xml_excluded.insert(predicate.as_str().to_owned());
                }
            }
        }
    }
    for constraint in &shape.constraints {
        if let Constraint::Closed { ignored, mode } = constraint {
            // What the closed shape permits an instance of `class`: under
            // `sh:closed true` the shape's own property paths; under
            // `sh:closed sh:ByTypes` (SHACL 1.2 Core §7.9.1) what the instance's
            // type `class` collects, plus `rdf:type`.
            let permitted = match mode {
                ClosedMode::Declared => permitted_paths.clone(),
                ClosedMode::ByTypes(index) => index
                    .properties(&Term::NamedNode(NamedNode::new_unchecked(class)))
                    .iter()
                    .map(|property| property.as_str().to_owned())
                    .chain(std::iter::once(rdf::TYPE.to_owned()))
                    .collect(),
            };
            info.closed_surfaces.push(ClosedSurface {
                direct_properties: permitted,
                ignored_properties: ignored
                    .iter()
                    .map(|node| node.as_str().to_owned())
                    .collect(),
            });
        }
    }
    Ok(())
}

/// The domain and range nodes of a property expression in the propagation
/// graph: node `2i` holds property `i`'s domains and `2i + 1` its ranges, and
/// an inverse exchanges the two.
const fn expression_nodes(index: usize, inverse: bool) -> (usize, usize) {
    if inverse {
        (index * 2 + 1, index * 2)
    } else {
        (index * 2, index * 2 + 1)
    }
}

fn propagate_property_facts(
    properties: &mut BTreeMap<String, PropertyFacts>,
    relations: &[PropertyRelation],
) -> Result<(), SchemaCompileError> {
    let names: Vec<String> = properties.keys().cloned().collect();
    let indices: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    let expression_count = input_count("property-expression nodes", names.len().checked_mul(2))?;
    let mut expression_graph = vec![BTreeSet::new(); expression_count];
    let mut functional_graph = vec![BTreeSet::new(); names.len()];

    for relation in relations {
        let left = indices[relation.left.iri()];
        let right = indices[relation.right.iri()];
        let (left_domain, left_range) = expression_nodes(left, relation.left.is_inverse());
        let (right_domain, right_range) = expression_nodes(right, relation.right.is_inverse());
        // Forward functionality follows a relation only between expressions of
        // the same direction: the inverse of a functional property is
        // inverse-functional, which selects no scalar representation.
        let same_direction = relation.left.is_inverse() == relation.right.is_inverse();
        match relation.kind {
            PropertyRelationKind::SubProperty => {
                add_edge(&mut expression_graph, right_domain, left_domain);
                add_edge(&mut expression_graph, right_range, left_range);
                if same_direction {
                    add_edge(&mut functional_graph, right, left);
                }
            }
            PropertyRelationKind::Equivalent => {
                add_bidirectional_edge(&mut expression_graph, left_domain, right_domain);
                add_bidirectional_edge(&mut expression_graph, left_range, right_range);
                if same_direction {
                    add_bidirectional_edge(&mut functional_graph, left, right);
                }
            }
        }
    }

    let mut expression_seeds = vec![BTreeSet::new(); expression_count];
    let mut functional_seeds = vec![BTreeSet::new(); names.len()];
    for (index, name) in names.iter().enumerate() {
        let facts = &properties[name];
        expression_seeds[index * 2].clone_from(&facts.domains);
        expression_seeds[index * 2 + 1].clone_from(&facts.ranges);
        functional_seeds[index].clone_from(&facts.functional);
    }
    let effective_expressions = propagate_sets(
        &expression_graph,
        expression_seeds,
        "propagated ontology expressions",
    )?;
    let effective_functionality = propagate_sets(
        &functional_graph,
        functional_seeds,
        "propagated functionality facts",
    )?;
    let mut effective_expressions = effective_expressions.into_iter();
    let mut effective_functionality = effective_functionality.into_iter();
    for name in &names {
        let facts = properties
            .get_mut(name)
            .expect("property index was built from this map");
        facts.domains = effective_expressions
            .next()
            .expect("each property has one propagated domain set");
        facts.ranges = effective_expressions
            .next()
            .expect("each property has one propagated range set");
        facts.functional = effective_functionality
            .next()
            .expect("each property has one propagated functionality set");
    }
    Ok(())
}

fn add_edge(graph: &mut [BTreeSet<usize>], source: usize, destination: usize) {
    graph[source].insert(destination);
}

fn add_bidirectional_edge(graph: &mut [BTreeSet<usize>], left: usize, right: usize) {
    add_edge(graph, left, right);
    add_edge(graph, right, left);
}

/// Whether `iri` is a datatype without any declaration: an XSD datatype,
/// `rdfs:Literal`, a member of the OWL 2 datatype map outside XSD
/// (`owl:real`, `owl:rational`, `rdf:PlainLiteral`, `rdf:XMLLiteral`), or an
/// RDF 1.2 datatype (`rdf:langString`, `rdf:dirLangString`, `rdf:HTML`,
/// `rdf:JSON`).
pub(crate) fn is_builtin_datatype(iri: &str) -> bool {
    iri.starts_with(crate::model::xsd::BASE) || is_builtin_non_xsd_datatype(iri)
}

/// The builtin datatypes whose IRIs are not in the XSD namespace.
pub(crate) fn is_builtin_non_xsd_datatype(iri: &str) -> bool {
    matches!(
        iri,
        RDFS_LITERAL
            | RDF_LANG_STRING
            | RDF_DIR_LANG_STRING
            | RDF_PLAIN_LITERAL
            | RDF_XML_LITERAL
            | RDF_HTML
            | RDF_JSON
            | OWL_REAL
            | OWL_RATIONAL
    )
}

fn class_supertypes(
    classes: &BTreeSet<String>,
    subclasses: &[(String, String)],
    equivalents: &[(String, String)],
) -> Result<BTreeMap<String, BTreeSet<String>>, SchemaCompileError> {
    let names: Vec<String> = classes.iter().cloned().collect();
    let indices: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    let mut graph = vec![BTreeSet::new(); names.len()];
    for (child, parent) in subclasses {
        if let (Some(&child), Some(&parent)) =
            (indices.get(child.as_str()), indices.get(parent.as_str()))
        {
            add_edge(&mut graph, parent, child);
        }
    }
    for (left, right) in equivalents {
        if let (Some(&left), Some(&right)) =
            (indices.get(left.as_str()), indices.get(right.as_str()))
        {
            add_bidirectional_edge(&mut graph, left, right);
        }
    }
    let seeds: Vec<BTreeSet<String>> = names
        .iter()
        .map(|name| BTreeSet::from([name.clone()]))
        .collect();
    let effective = propagate_sets(&graph, seeds, "propagated class memberships")?;
    Ok(names.into_iter().zip(effective).collect())
}

/// Propagate ordered fact sets through a directed graph after condensing every
/// legal cycle into one strongly connected component.
fn propagate_sets<T: Clone + Ord>(
    graph: &[BTreeSet<usize>],
    seeds: Vec<BTreeSet<T>>,
    resource: &'static str,
) -> Result<Vec<BTreeSet<T>>, SchemaCompileError> {
    // Every output node can hold at most the union of the input seed facts.
    let distinct: BTreeSet<&T> = seeds.iter().flat_map(BTreeSet::iter).collect();
    let limit = input_count(resource, graph.len().checked_mul(distinct.len()))?;
    propagate_sets_with_limit(graph, seeds, resource, limit)
}

fn propagate_sets_with_limit<T: Clone + Ord>(
    graph: &[BTreeSet<usize>],
    seeds: Vec<BTreeSet<T>>,
    resource: &'static str,
    limit: usize,
) -> Result<Vec<BTreeSet<T>>, SchemaCompileError> {
    debug_assert_eq!(graph.len(), seeds.len());
    if graph.is_empty() {
        return Ok(Vec::new());
    }
    let components = purrdf_core::graph::scc_component_index::<BTreeSet<usize>>(graph);
    let component_count = components.iter().copied().max().map_or(0, |max| max + 1);
    let mut values = vec![BTreeSet::new(); component_count];
    let mut materialized = 0_usize;
    for (node, facts) in seeds.into_iter().enumerate() {
        for fact in facts {
            insert_propagated_fact(
                &mut values[components[node]],
                fact,
                &mut materialized,
                resource,
                limit,
            )?;
        }
    }

    let mut dag = vec![BTreeSet::new(); component_count];
    let mut indegree = vec![0_usize; component_count];
    for (source, destinations) in graph.iter().enumerate() {
        let source_component = components[source];
        for &destination in destinations {
            let destination_component = components[destination];
            if source_component != destination_component
                && dag[source_component].insert(destination_component)
            {
                indegree[destination_component] += 1;
            }
        }
    }

    let mut ready: BTreeSet<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(component, &degree)| (degree == 0).then_some(component))
        .collect();
    let mut visited = 0_usize;
    while let Some(component) = ready.pop_first() {
        visited += 1;
        let inherited: Vec<T> = values[component].iter().cloned().collect();
        for &destination in &dag[component] {
            for fact in &inherited {
                insert_propagated_fact(
                    &mut values[destination],
                    fact.clone(),
                    &mut materialized,
                    resource,
                    limit,
                )?;
            }
            indegree[destination] -= 1;
            if indegree[destination] == 0 {
                ready.insert(destination);
            }
        }
    }
    debug_assert_eq!(visited, component_count, "component graph is acyclic");
    let output_entries = components.iter().fold(0_usize, |total, &component| {
        total.saturating_add(values[component].len())
    });
    enforce_limit(resource, output_entries, limit)?;
    Ok(components
        .into_iter()
        .map(|component| values[component].clone())
        .collect())
}

fn insert_propagated_fact<T: Ord>(
    destination: &mut BTreeSet<T>,
    fact: T,
    materialized: &mut usize,
    resource: &'static str,
    limit: usize,
) -> Result<(), SchemaCompileError> {
    if destination.get(&fact).is_none() {
        let observed = input_count(resource, materialized.checked_add(1))?;
        enforce_limit(resource, observed, limit)?;
        destination.insert(fact);
        *materialized = observed;
    }
    Ok(())
}

/// The canonical rendering of one carried conjunct, and of a union's members,
/// computed once however many classes inherit the conjunct, keyed by the
/// carried conjunct's address.
#[derive(Debug)]
struct ConjunctInfo {
    canonical: String,
    union_members: Option<BTreeSet<String>>,
}

fn conjunct_infos(class_axioms: &[ClassAxiom]) -> BTreeMap<usize, ConjunctInfo> {
    let mut infos = BTreeMap::new();
    for axiom in class_axioms {
        for (_, conjuncts) in &axiom.carriers {
            for conjunct in conjuncts {
                infos
                    .entry(std::ptr::from_ref(conjunct).addr())
                    .or_insert_with(|| ConjunctInfo {
                        canonical: conjunct.canonical(),
                        union_members: match conjunct {
                            OntologyExpression::Union(members) => {
                                Some(members.iter().map(OntologyExpression::canonical).collect())
                            }
                            _ => None,
                        },
                    });
            }
        }
    }
    infos
}

/// What one eligible class inherits from the anonymous class axioms on it and
/// its superclasses, and which of those it owns: the ones no eligible strict
/// ancestor also inherits.
#[derive(Debug, Default)]
struct ClassExpressionFacts<'a> {
    /// `(axiom index, conjunct)` inherited, canonically ordered.
    entries: Vec<(usize, &'a OntologyExpression)>,
    /// The inherited entries no eligible strict ancestor inherits.
    owned: BTreeSet<(usize, &'a OntologyExpression)>,
    /// The eligible classes strictly above this one (not in its equivalence
    /// cycle).
    ancestors: BTreeSet<&'a str>,
    anonymous: AnonymousSupers<'a>,
    /// Restrictions on one named property, asserted as top-level conjuncts.
    restrictions: BTreeMap<&'a str, BTreeSet<&'a Restriction>>,
    /// Properties a restriction asserted of the class itself restricts: a top-
    /// level conjunct, or a disjunct or conjunct of one.
    admitted: BTreeSet<&'a str>,
    /// Every named property any conjunct restricts, at any depth.
    mentioned: BTreeSet<&'a str>,
    /// Named properties an inherited top-level `owl:hasSelf` restricts: no
    /// schema keyword states it, so the cell is no exact representation.
    self_restricted: BTreeSet<&'a str>,
    /// Owned top-level restrictions on each named property, with their axiom.
    owned_restrictions: BTreeMap<&'a str, Vec<(usize, &'a Restriction)>>,
    /// The nearest owners of restrictions on each property (filled once every
    /// class's ownership is known).
    restriction_owners: BTreeMap<&'a str, Vec<&'a str>>,
}

impl<'a> ClassExpressionFacts<'a> {
    fn new(
        entries: Vec<(usize, &'a OntologyExpression)>,
        owned: BTreeSet<(usize, &'a OntologyExpression)>,
        ancestors: BTreeSet<&'a str>,
        infos: &'a BTreeMap<usize, ConjunctInfo>,
    ) -> Self {
        let mut facts = Self {
            entries,
            owned,
            ancestors,
            ..Self::default()
        };
        for &(_, conjunct) in &facts.entries {
            conjunct.focus_restricted(&mut facts.admitted);
            match conjunct {
                OntologyExpression::Named(_) => continue,
                OntologyExpression::Restriction(on, restriction) => {
                    if let Some(iri) = on.named()
                        && matches!(**restriction, Restriction::HasSelf)
                    {
                        facts.self_restricted.insert(iri);
                    }
                    if let Some(iri) = on.named()
                        && !matches!(**restriction, Restriction::HasSelf)
                    {
                        facts
                            .restrictions
                            .entry(iri)
                            .or_default()
                            .insert(restriction);
                    }
                }
                _ => {}
            }
            if let Some(info) = infos.get(&std::ptr::from_ref(conjunct).addr()) {
                facts.anonymous.canonical.insert(info.canonical.as_str());
                if let Some(members) = &info.union_members {
                    facts.anonymous.unions.push(members);
                }
            }
            let mentioned = &mut facts.mentioned;
            let _: Result<(), ()> = conjunct.visit_restrictions(&mut |on, _| {
                if let Some(iri) = on.named() {
                    mentioned.insert(iri);
                }
                Ok(())
            });
        }
        for &(axiom, conjunct) in &facts.owned {
            if let OntologyExpression::Restriction(on, restriction) = conjunct
                && let Some(iri) = on.named()
                && !matches!(**restriction, Restriction::HasSelf)
            {
                facts
                    .owned_restrictions
                    .entry(iri)
                    .or_default()
                    .push((axiom, restriction));
            }
        }
        facts
    }
}

/// A subset of `classes` every member of `classes` is at or above, visiting
/// the deepest first (a class below another has more supertypes) and keeping
/// each one no kept class is below.
fn lowest_of<'a>(
    classes: &BTreeSet<&'a str>,
    supers_of: &impl Fn(&str) -> &'a BTreeSet<String>,
) -> Vec<&'a str> {
    let mut deepest_first: Vec<&'a str> = classes.iter().copied().collect();
    deepest_first.sort_by_cached_key(|&class| std::cmp::Reverse(supers_of(class).len()));
    let mut kept: Vec<&'a str> = Vec::new();
    for class in deepest_first {
        if !kept.iter().any(|&below| supers_of(below).contains(class)) {
            kept.push(class);
        }
    }
    kept
}

/// The minimal elements of `candidates` under the class hierarchy: those with
/// no other candidate strictly below them, in `candidates`' order.
///
/// A class strictly below another has strictly more eligible strict
/// ancestors, so the candidates are visited deepest first: each is minimal
/// unless it is above one already kept. That compares each candidate with the
/// kept ones only (in a chain, one), not with every other candidate, so the
/// nearest owners along a hierarchy `d` deep cost `O(d log d)`, not `O(d²)`.
fn nearest<'a>(
    candidates: &[&'a str],
    class_facts: &BTreeMap<&str, ClassExpressionFacts<'a>>,
) -> Vec<&'a str> {
    let depth = |class: &str| {
        class_facts
            .get(class)
            .map_or(0, |facts| facts.ancestors.len())
    };
    let mut deepest_first: Vec<&'a str> = candidates.to_vec();
    deepest_first.sort_by_cached_key(|&class| std::cmp::Reverse(depth(class)));
    let mut kept: Vec<&'a str> = Vec::new();
    for candidate in deepest_first {
        let above_a_kept_one = kept.iter().any(|&below| {
            class_facts
                .get(below)
                .is_some_and(|facts| facts.ancestors.contains(candidate))
        });
        if !above_a_kept_one {
            kept.push(candidate);
        }
    }
    let kept: BTreeSet<&str> = kept.into_iter().collect();
    candidates
        .iter()
        .copied()
        .filter(|candidate| kept.contains(candidate))
        .collect()
}

mod assembly;
use assembly::assemble_surface;

#[cfg(test)]
mod tests;
