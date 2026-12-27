// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SHACL-SPARQL result annotations: read at load, applied per solution.
//!
//! SHACL 1.2 SPARQL Extensions, "Annotation Properties": "Implementations that
//! support this feature make it possible to inject annotation properties into the
//! validation result nodes created for each solution produced by the SELECT queries
//! of a SPARQL-based constraint or constraint component. Any such annotation
//! property needs to be declared via a value of sh:resultAnnotation at the subject
//! of the sh:select or sh:ask triple. The values of sh:resultAnnotation are called
//! result annotations and are either IRIs or blank nodes."
//!
//! Its syntax rules, each enforced at load:
//!
//! * `sh:annotationProperty` — "Each result annotation has exactly one value for
//!   the property sh:annotationProperty and this value is an IRI."
//! * `sh:annotationVarName` — "Each result annotation has at most 1 value for the
//!   property sh:annotationVarName and this value is literal with datatype
//!   xsd:string." The name must also be a SPARQL `VARNAME`: a name no query can
//!   bind would make the annotation silently fall back to its defaults for every
//!   solution, which is the author's mistake reported as nothing.
//! * `sh:annotationValue` — "Constant RDF terms that shall be used as default
//!   values."
//!
//! Beyond the specification's text, an annotation property that is itself a term
//! of the SHACL validation-report vocabulary (`sh:focusNode`, `sh:resultMessage`,
//! …) is refused: injecting it would give a validation result a second focus node
//! or a message no constraint declared, so the report would state something the
//! validation did not find.
//!
//! The mapping, per solution ([`annotate`]): "Use the value of the property
//! sh:annotationVarName. If no such value exists, use the local name of the value
//! of sh:annotationProperty as the variable name. If a variable name could be
//! determined, then the SHACL processor copies the binding for the given variable
//! as a value for the property specified using sh:annotationProperty into the
//! validation result that is being produced for the current solution. If the
//! variable has no binding in the result set solution, then the values of
//! sh:annotationValue are used, if present."

use ::purrdf_rdf::RdfDataset;

use crate::data::{GraphFilter, native_quads, objects_of};
use crate::model::{sh, xsd};
use crate::shapes::ResultAnnotation;
use crate::spec::census::{self, Role, TermClass};
use crate::term::{NamedNode, Term, canonical_cmp};

/// The predicates a result-annotation node may carry besides `rdf:type`.
const ANNOTATION_TERMS: [&str; 3] = [
    sh::ANNOTATION_PROPERTY,
    sh::ANNOTATION_VAR_NAME,
    sh::ANNOTATION_VALUE,
];

/// Original executable and result annotation refused while loading a SHACL graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnnotationError {
    executable: Term,
    node: Term,
    issue: AnnotationIssue,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AnnotationIssue {
    NodeKind,
    UnknownPredicate(NamedNode),
    Property(Vec<Term>),
    ReportProperty(NamedNode),
    Variable(Vec<Term>),
}

impl PartialOrd for AnnotationError {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AnnotationError {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        fn fields(issue: &AnnotationIssue) -> (u8, &str, &[Term]) {
            match issue {
                AnnotationIssue::NodeKind => (0, "", &[]),
                AnnotationIssue::UnknownPredicate(p) => (1, p.as_str(), &[]),
                AnnotationIssue::Property(values) => (2, "", values),
                AnnotationIssue::ReportProperty(p) => (3, p.as_str(), &[]),
                AnnotationIssue::Variable(values) => (4, "", values),
            }
        }
        let (kind, predicate, values) = fields(&self.issue);
        let (other_kind, other_predicate, other_values) = fields(&other.issue);
        canonical_cmp(&self.executable, &other.executable)
            .then_with(|| canonical_cmp(&self.node, &other.node))
            .then_with(|| kind.cmp(&other_kind))
            .then_with(|| predicate.cmp(other_predicate))
            .then_with(|| {
                values
                    .iter()
                    .zip(other_values)
                    .map(|(left, right)| canonical_cmp(left, right))
                    .find(|order| order.is_ne())
                    .unwrap_or_else(|| values.len().cmp(&other_values.len()))
            })
    }
}

impl AnnotationError {
    pub(crate) const fn rule(&self) -> Option<&'static str> {
        match self.issue {
            AnnotationIssue::NodeKind => Some("resultAnnotation-nodeKind"),
            AnnotationIssue::Property(_) => Some("annotationProperty"),
            AnnotationIssue::Variable(_) => Some("annotationVarName"),
            AnnotationIssue::UnknownPredicate(_) | AnnotationIssue::ReportProperty(_) => None,
        }
    }
}

impl thin_rust_error::StructuredError for AnnotationError {
    thin_rust_error::error_visit! {
        @record self { executable, node, issue } => "shacl-result-annotation" {
            "executable" => Record(&self.executable),
            "node" => Record(&self.node),
            "issue" => Record(&self.issue),
        }
    }
}

impl thin_rust_error::StructuredError for AnnotationIssue {
    thin_rust_error::error_visit! {
        NodeKind => "shacl-result-annotation-node-kind" {},
        UnknownPredicate(predicate) => "shacl-result-annotation-predicate" { "predicate" => Identifier(predicate.as_str()) },
        Property(values) => "shacl-result-annotation-property" {
            "count" => Unsigned(values.len() as u128),
            "values" => List(values.iter().map(|value|thin_rust_error::ErrorValue::Record(value))),
        },
        ReportProperty(property) => "shacl-result-annotation-report-property" { "property" => Identifier(property.as_str()) },
        Variable(values) => "shacl-result-annotation-variable" {
            "count" => Unsigned(values.len() as u128),
            "values" => List(values.iter().map(|value|thin_rust_error::ErrorValue::Record(value))),
        },
    }
}

impl std::error::Error for AnnotationError {}

impl std::fmt::Display for AnnotationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            executable,
            node,
            issue,
        } = self;
        match issue {
            AnnotationIssue::NodeKind => write!(
                f,
                "sh:resultAnnotation on {executable} is {node}; SHACL 1.2 SPARQL Extensions: \
                     result annotations \"are either IRIs or blank nodes\""
            ),
            AnnotationIssue::UnknownPredicate(predicate) => {
                let p = predicate.as_str();
                write!(
                    f,
                    "result annotation {node} carries <{p}>, which is not sh:annotationProperty, \
                 sh:annotationVarName or sh:annotationValue; it is refused rather than \
                 silently ignored"
                )
            }
            AnnotationIssue::Property(properties) => write!(
                f,
                "result annotation {node} has {} sh:annotationProperty value(s); SHACL 1.2 \
                     SPARQL Extensions: \"Each result annotation has exactly one value for the \
                     property sh:annotationProperty and this value is an IRI\"",
                properties.len()
            ),
            AnnotationIssue::ReportProperty(property) => write!(
                f,
                "result annotation {node} names <{}> as its sh:annotationProperty, a property of \
                 the SHACL validation-report vocabulary; injecting it would make every result \
                 state a report fact no constraint produced",
                property.as_str()
            ),
            AnnotationIssue::Variable(names) => match names.as_slice() {
                [single] => write!(
                    f,
                    "sh:annotationVarName on result annotation {node} is {single}; it must be an \
                     xsd:string literal that is a SPARQL variable name (without its ? or $ \
                     sigil), or no solution could ever bind it"
                ),
                _ => write!(
                    f,
                    "result annotation {node} has {} sh:annotationVarName values; SHACL 1.2 \
                     SPARQL Extensions: \"Each result annotation has at most 1 value for the \
                     property sh:annotationVarName\"",
                    names.len()
                ),
            },
        }
    }
}

fn refusal(
    executable: &Term,
    node: &Term,
    issue: AnnotationIssue,
) -> crate::error::DeclarationFailure {
    use purrdf_lex::allocation::{Memory, Resident};
    let capture = || {
        Memory::new(&mut Resident).boxed(AnnotationError {
            executable: executable.try_clone()?,
            node: node.try_clone()?,
            issue,
        })
    };
    crate::error::DeclarationFailure::annotation(capture())
}

/// Every result annotation `executable` (the subject of an `sh:select` or `sh:ask`
/// triple) declares, in canonical order.
///
/// # Errors
///
/// A value of `sh:resultAnnotation` that is a literal or a triple term, an
/// annotation without exactly one IRI `sh:annotationProperty`, with more than one
/// `sh:annotationVarName` or one that is not an `xsd:string` naming a SPARQL
/// variable, an annotation property of the SHACL report vocabulary, or a SHACL term
/// on the annotation node that is none of the three annotation properties.
pub(crate) fn parse(
    data: &RdfDataset,
    executable: &Term,
) -> Result<Vec<ResultAnnotation>, crate::error::DeclarationFailure> {
    let mut out = Vec::new();
    for node in objects_of(data, executable, sh::RESULT_ANNOTATION) {
        if !matches!(node, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(refusal(executable, &node, AnnotationIssue::NodeKind));
        }
        out.push(parse_one(data, executable, &node)?);
    }
    sort(&mut out);
    Ok(out)
}

/// The canonical order of a list of result annotations — by property, then
/// variable, then default values in canonical term order — without repeats. The
/// parser keeps this order and the prepared-product reader refuses any other.
pub(crate) fn sort(annotations: &mut Vec<ResultAnnotation>) {
    annotations.sort_by(|a, b| {
        a.property
            .cmp(&b.property)
            .then_with(|| a.variable.cmp(&b.variable))
            .then_with(|| {
                a.default_values
                    .iter()
                    .zip(&b.default_values)
                    .map(|(x, y)| canonical_cmp(x, y))
                    .find(|order| order.is_ne())
                    .unwrap_or_else(|| a.default_values.len().cmp(&b.default_values.len()))
            })
    });
    annotations.dedup();
}

/// One result-annotation node.
fn parse_one(
    data: &RdfDataset,
    executable: &Term,
    node: &Term,
) -> Result<ResultAnnotation, crate::error::DeclarationFailure> {
    for (_, predicate, _) in native_quads(data, Some(node), None, None, GraphFilter::AnyGraph) {
        let p = predicate.as_str();
        if !census::is_census_namespace(p) || ANNOTATION_TERMS.contains(&p) {
            continue;
        }
        if census::classify(p).is_some_and(|row| row.class == TermClass::NonValidating) {
            continue;
        }
        return Err(refusal(
            executable,
            node,
            AnnotationIssue::UnknownPredicate(predicate),
        ));
    }
    let properties: Vec<Term> = objects_of(data, node, sh::ANNOTATION_PROPERTY);
    let property = match properties.as_slice() {
        [Term::NamedNode(property)] => property.clone(),
        _ => {
            return Err(refusal(
                executable,
                node,
                AnnotationIssue::Property(properties),
            ));
        }
    };
    if let Some(row) = census::classify(property.as_str())
        && row.class == TermClass::Structural(Role::Report)
    {
        return Err(refusal(
            executable,
            node,
            AnnotationIssue::ReportProperty(property),
        ));
    }
    let names: Vec<Term> = objects_of(data, node, sh::ANNOTATION_VAR_NAME);
    let variable = match names.as_slice() {
        [] => {
            // "If no such value exists, use the local name of the value of
            // sh:annotationProperty as the variable name." A local name that is not a
            // SPARQL variable name determines no variable, and then only the defaults
            // apply ("If a variable name could be determined, …").
            let local = purrdf_iri::local_name(property.as_str()).to_owned();
            purrdf_sparql_algebra::lexer::is_varname(&local).then_some(local)
        }
        [Term::Literal(name)]
            if name.datatype_str() == xsd::STRING
                && purrdf_sparql_algebra::lexer::is_varname(name.value()) =>
        {
            Some(name.value().to_owned())
        }
        _ => {
            return Err(refusal(executable, node, AnnotationIssue::Variable(names)));
        }
    };
    let mut default_values: Vec<Term> = objects_of(data, node, sh::ANNOTATION_VALUE);
    crate::term::sort_terms_canonical(&mut default_values);
    default_values.dedup();
    Ok(ResultAnnotation {
        property,
        variable,
        default_values,
    })
}

/// The annotation pairs one solution gives a validation result: for each
/// annotation, the solution's binding of its variable (looked up with `binding`),
/// or else its default values. Sorted by property, then canonical term order,
/// without duplicates. Allocates nothing when `annotations` is empty.
pub(crate) fn annotate(
    annotations: &[ResultAnnotation],
    mut binding: impl FnMut(&str) -> Option<Term>,
) -> Vec<(NamedNode, Term)> {
    if annotations.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(NamedNode, Term)> = Vec::new();
    for annotation in annotations {
        match annotation.variable.as_deref().and_then(&mut binding) {
            Some(value) => out.push((annotation.property.clone(), value)),
            None => out.extend(
                annotation
                    .default_values
                    .iter()
                    .map(|value| (annotation.property.clone(), value.clone())),
            ),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| canonical_cmp(&a.1, &b.1)));
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::annotate;
    use crate::shapes::ResultAnnotation;
    use crate::term::{Literal, NamedNode, Term};

    fn iri(local: &str) -> NamedNode {
        NamedNode::from(format!("http://example.org/ns#{local}").as_str())
    }

    #[test]
    fn a_bound_variable_wins_and_an_unbound_one_takes_the_defaults() {
        let annotations = [
            ResultAnnotation {
                property: iri("time"),
                variable: Some("time".to_owned()),
                default_values: vec![Term::Literal(Literal::new_simple_literal("never"))],
            },
            ResultAnnotation {
                property: iri("who"),
                variable: Some("who".to_owned()),
                default_values: vec![Term::Literal(Literal::new_simple_literal("nobody"))],
            },
        ];
        let now = Term::Literal(Literal::new_simple_literal("now"));
        let pairs = annotate(&annotations, |name| (name == "time").then(|| now.clone()));
        assert_eq!(
            pairs,
            vec![
                (iri("time"), now),
                (
                    iri("who"),
                    Term::Literal(Literal::new_simple_literal("nobody"))
                ),
            ]
        );
    }

    #[test]
    fn no_variable_means_only_the_defaults() {
        let annotations = [ResultAnnotation {
            property: iri("created-at"),
            variable: None,
            default_values: vec![],
        }];
        assert_eq!(
            annotate(&annotations, |_| panic!("no variable to look up")),
            Vec::<(NamedNode, Term)>::new()
        );
    }
}
