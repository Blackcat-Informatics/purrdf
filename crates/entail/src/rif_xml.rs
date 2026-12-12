// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RIF-in-XML parsing with caller-owned import resolution.
//!
//! # `xml:base`
//!
//! RIF-in-XML is an XML dialect, so XML Base governs it exactly as it governs RDF/XML:
//! `xml:base` on an element establishes the base IRI for that element's subtree, an
//! `xml:base` may itself be relative (and then resolves against the base already in
//! force, RFC-3986 §5.1.1), and every IRI-valued attribute and IRI-valued element
//! content resolves against the base in force where it appears.
//!
//! That matters more here than in a data document: a RIF `Const` of type `rif:iri`
//! becomes a rule-head or rule-body PREDICATE, and an `Import` location names a graph to
//! fetch. A relative reference left unresolved does not fail loudly, it silently denotes
//! a different predicate than the author wrote — so this parser has no "no base in scope,
//! keep the raw text" fallthrough. With no base in scope a relative reference is
//! [`purrdf_iri::IriError::NoBase`], retained by [`RifXmlError::Iri`].
//!
//! The structure mirrors `purrdf_rdf`'s RDF/XML codec rather than inventing a second one:
//! one [`BaseScope`] rebound per element on the way down, and no RFC-3986 arithmetic of
//! its own — resolution is [`BaseScope::resolve`] throughout.

use std::borrow::Cow;
use std::sync::Arc;

use purrdf_core::{RdfDataset, TermValue};
use purrdf_iri::{BaseIri, BaseOrigin, BaseScope};
use purrdf_lex::walk::WorkList;
use purrdf_lex::xml::{DEFAULT_MAX_DEPTH, Document, Dtd, Node, Options};

use crate::{
    Atom, EntailError, Fact, Materialization, Regime, RifTerm, RifVariableError, Rule, RuleSet,
    materialize,
};

use purrdf_iri::vocab::rdf::PLAIN_LITERAL;
use purrdf_iri::vocab::rif::NS as RIF_NS;
/// The reserved XML namespace `xml:base` lives in (XML Base, §3).
use purrdf_iri::vocab::xml::NS as XML_NS;
use purrdf_xsd::datatype::{XSD_LANGUAGE, XSD_NAME, XSD_NCNAME, XSD_NMTOKEN, XSD_NS};
use purrdf_xsd::{XsdDatatype, normalize_whitespace_collapse, normalize_whitespace_replace};

mod error;
pub use error::{RifComponent, RifIriPhase, RifXmlError};

/// One RIF `Import` directive. Fetching its location is deliberately caller-owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RifImport {
    /// The import location, **resolved** against the base in force where the
    /// `<location>` appeared. Fetching it is the caller's; spelling it is not — an
    /// unresolved relative location would name a different graph for every reader.
    pub location: String,
    /// Optional W3C entailment-profile IRI, likewise resolved against the base in force.
    pub profile: Option<String>,
}

/// A parsed RIF document before external imports are resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRifDocument {
    /// Facts and rules carried directly by the document.
    pub ruleset: RuleSet,
    /// Imports in document order.
    pub imports: Vec<RifImport>,
}

/// Parse normative RIF XML into PurRDF's monotonic definite-Horn model.
///
/// An unquantified frame implication must be ground. An empty `And` premise
/// in such an implication asserts its head frames as facts.
/// Nested groups contribute their sentences in document order, with each
/// group's XML base applying to its subtree.
/// XSD constants retain the literal text decoded by the XML reader.
/// An `rdf:PlainLiteral` constant uses the last `@` in its decoded text to
/// separate the lexical form from the language tag. An empty suffix denotes
/// an `xsd:string`. A nonempty suffix denotes an `rdf:langString`.
///
/// `base` is the caller-supplied base IRI (RFC-3986 §5.1.2) — the document's own
/// retrieval IRI when the caller read it from somewhere, and `None` for a rule document
/// handed over as bytes with no origin. An in-document `xml:base` (§5.1.1) takes
/// precedence over it, exactly as in RDF/XML. With neither, a relative IRI reference in
/// the document is a hard error rather than a predicate silently renamed.
///
/// # Errors
///
/// Returns [`EntailError::RifXml`] for malformed XML, a non-absolute `base`, an
/// unresolvable relative IRI reference, and every unsupported or unexpected construct;
/// the parser never skips unknown semantics.
pub fn parse_rif_xml(text: &str, base: Option<&str>) -> Result<ParsedRifDocument, EntailError> {
    let scope = base_scope(base)?;
    parse_document(text, &scope).map_err(EntailError::from)
}

/// The initial base scope: rooted at the caller's `base`, or empty when there is none.
///
/// A caller-supplied base must be absolute (RFC-3986 §5.1's precondition), which
/// [`BaseIri::parse`] checks once here so no resolution site downstream has to.
fn base_scope(base: Option<&str>) -> Result<BaseScope, RifXmlError> {
    match base {
        None => Ok(BaseScope::empty()),
        Some(text) => BaseIri::parse(text)
            .map(|iri| BaseScope::rooted(iri, BaseOrigin::Caller))
            .map_err(|cause| RifXmlError::Iri {
                phase: RifIriPhase::CallerBase,
                reference: text.to_owned(),
                base: None,
                cause,
            }),
    }
}

/// Resolve imports through a caller callback and merge their materialized
/// default-graph facts into the rule set.
///
/// The callback owns all I/O. `OWL-Direct` imports use OWL-RL's sound atomic-fact
/// subset; RDF, RDFS, and OWL-RL imports use their corresponding closure.
///
/// # Errors
///
/// Propagates resolver and entailment failures.
pub fn resolve_rif_imports<F>(
    parsed: ParsedRifDocument,
    mut resolver: F,
) -> Result<RuleSet, EntailError>
where
    F: FnMut(&RifImport) -> Result<Arc<RdfDataset>, EntailError>,
{
    let mut ruleset = parsed.ruleset;
    let mut imported_facts = Vec::new();
    for import in &parsed.imports {
        let source = resolver(import)?;
        // The import lane consumes the closure's FACTS; its report belongs to the RDFS /
        // OWL-RL run that produced them, not to the RIF rule set being assembled here, so
        // it is bound and dropped rather than folded into a claim about the rule set.
        let (closed, _report) = materialize(&source, import_plan(import.profile.as_deref()))?;
        imported_facts.clear();
        fill_dataset_facts(&closed, &mut imported_facts);
        ruleset.facts.append(&mut imported_facts);
    }
    Ok(ruleset)
}

fn parse_document(text: &str, base: &BaseScope) -> Result<ParsedRifDocument, RifXmlError> {
    // The W3C RIF documents declare their namespace IRIs as internal general entities
    // (`<!DOCTYPE Document [ <!ENTITY rif "…"> … ]>`, used as `xmlns="&rif;"` and
    // `type="&xs;string"`), which XML 1.0 §5.1 obliges even a non-validating processor to
    // expand. The internal subset is read for exactly that. Nothing is fetched: a
    // reference to an external entity is refused, and so is a document naming an external
    // subset or external parameter entity, whose default attributes and entity
    // declarations would otherwise be silently unapplied.
    let options = Options {
        dtd: Dtd::internal_subset(),
        ..Options::default()
    };
    let document = Document::parse_with_options(text, options).map_err(|cause| {
        let (line, column) = cause.line_column(text);
        RifXmlError::Xml {
            cause,
            line,
            column,
        }
    })?;
    if document.declarations_unread() {
        return Err(RifXmlError::ExternalDeclarations);
    }
    let root = document.root_element();
    require(&root, "Document")?;
    // `xml:base` on the document element scopes the whole document.
    let base = enter(&root, base)?;
    let mut ruleset = RuleSet::default();
    let mut imports = Vec::new();
    let mut payload_seen = false;
    for child in root.element_children() {
        let base = enter(&child, &base)?;
        match local_name(&child)? {
            "directive" => collect_import(&child, &mut imports, &base)?,
            "payload" => {
                require_unique_child("Document", "payload", payload_seen)?;
                payload_seen = true;
                parse_payload(&child, &mut ruleset, &base)?;
            }
            "meta" | "id" => {}
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Document",
                    element: other.to_owned(),
                });
            }
        }
    }
    Ok(ParsedRifDocument { ruleset, imports })
}

fn collect_import(
    directive: &Node<'_, '_>,
    imports: &mut Vec<RifImport>,
    base: &BaseScope,
) -> Result<(), RifXmlError> {
    let import = only_element(directive, "Import")?;
    let base = enter(&import, base)?;
    let mut location = None;
    let mut profile = None;
    for child in import.element_children() {
        let base = enter(&child, &base)?;
        let (element, target) = match local_name(&child)? {
            "location" => ("location", &mut location),
            "profile" => ("profile", &mut profile),
            "meta" | "id" => continue,
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Import",
                    element: other.to_owned(),
                });
            }
        };
        require_unique_child("Import", element, target.is_some())?;
        // Both fields are IRI references subject to the child's XML base.
        *target = Some(iri_ref(&trimmed_text_of(&child), &base)?);
    }
    imports.push(RifImport {
        location: location.ok_or(RifComponent::ImportLocation)?,
        profile,
    });
    Ok(())
}

fn parse_payload(
    payload: &Node<'_, '_>,
    ruleset: &mut RuleSet,
    base: &BaseScope,
) -> Result<(), RifXmlError> {
    let group = only_element(payload, "Group")?;
    // Each nested group adds both a sentence and a Group element to the XML
    // path. The XML reader's depth limit bounds the number of live group cursors.
    let mut groups = WorkList::<_, { DEFAULT_MAX_DEPTH / 2 }>::with((
        group.element_children(),
        enter(&group, base)?,
    ));
    while let Some((children, base)) = groups.top_mut() {
        let Some(child) = children.next() else {
            groups.pop();
            continue;
        };
        let base = enter(&child, base)?;
        match local_name(&child)? {
            "sentence" => {
                let sentence = single_element(&child, "sentence")?;
                let base = enter(&sentence, &base)?;
                match local_name(&sentence)? {
                    "Group" => {
                        let nested = (sentence.element_children(), Cow::Owned(base.into_owned()));
                        groups.push(nested);
                    }
                    name => parse_statement(&sentence, name, ruleset, &base)?,
                }
            }
            "meta" | "id" | "behavior" => {}
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Group",
                    element: other.to_owned(),
                });
            }
        }
    }
    Ok(())
}

fn parse_statement(
    sentence: &Node<'_, '_>,
    name: &str,
    ruleset: &mut RuleSet,
    base: &BaseScope,
) -> Result<(), RifXmlError> {
    match name {
        "Frame" => {
            for atom in parse_frame(sentence, base)? {
                ruleset.push_fact(ground_fact(atom)?);
            }
            Ok(())
        }
        "Forall" => {
            ruleset.push_rule(parse_forall(sentence, base)?);
            Ok(())
        }
        "Implies" => push_ground_implication(parse_implies(sentence, base)?, ruleset),
        other => Err(RifXmlError::UnexpectedNode {
            position: "sentence body",
            element: other.to_owned(),
        }),
    }
}

fn parse_forall(forall: &Node<'_, '_>, base: &BaseScope) -> Result<Rule, RifXmlError> {
    let mut formula = None;
    let mut declared: Vec<String> = Vec::new();
    for child in forall.element_children() {
        match local_name(&child)? {
            "declare" => {
                for var in child.element_children() {
                    let element = local_name(&var)?;
                    if element != "Var" {
                        return Err(RifXmlError::UnexpectedNode {
                            position: "declare",
                            element: element.to_owned(),
                        });
                    }
                    declared.push(trimmed_text_of(&var));
                }
            }
            "meta" | "id" => {}
            "formula" => {
                require_unique_child("Forall", "formula", formula.is_some())?;
                formula = Some(child);
            }
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Forall",
                    element: other.to_owned(),
                });
            }
        }
    }
    let formula = formula.ok_or(RifComponent::ForallFormula)?;
    let base = enter(&formula, base)?;
    let implies = single_element(&formula, "formula")?;
    require(&implies, "Implies")?;
    let base = enter(&implies, &base)?;
    let rule = parse_implies(&implies, &base)?;
    for atom in rule.body.iter().chain(&rule.head) {
        for term in [&atom.s, &atom.p, &atom.o] {
            if let RifTerm::Var(name) = term
                && !declared.contains(name)
            {
                return Err(RifVariableError::Undeclared(name.clone()).into());
            }
        }
    }
    Ok(rule)
}

fn parse_implies(implies: &Node<'_, '_>, base: &BaseScope) -> Result<Rule, RifXmlError> {
    let mut body = None;
    let mut head = None;
    for child in implies.element_children() {
        let base = enter(&child, base)?;
        let (context, target) = match local_name(&child)? {
            "if" => ("if", &mut body),
            "then" => ("then", &mut head),
            "meta" | "id" => continue,
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Implies",
                    element: other.to_owned(),
                });
            }
        };
        require_unique_child("Implies", context, target.is_some())?;
        let inner = single_element(&child, context)?;
        let inner_base = enter(&inner, &base)?;
        *target = Some(parse_conjunction(&inner, &inner_base)?);
    }
    Ok(Rule {
        body: body.ok_or(RifComponent::ImpliesIf)?,
        head: head.ok_or(RifComponent::ImpliesThen)?,
    })
}

fn push_ground_implication(rule: Rule, ruleset: &mut RuleSet) -> Result<(), RifXmlError> {
    for atom in rule.body.iter().chain(&rule.head) {
        for term in [&atom.s, &atom.p, &atom.o] {
            if let RifTerm::Var(name) = term {
                return Err(RifVariableError::Unquantified(name.clone()).into());
            }
        }
    }
    if rule.body.is_empty() {
        for atom in rule.head {
            ruleset.push_fact(ground_fact(atom)?);
        }
    } else {
        ruleset.push_rule(rule);
    }
    Ok(())
}

fn parse_conjunction(node: &Node<'_, '_>, base: &BaseScope) -> Result<Vec<Atom>, RifXmlError> {
    match local_name(node)? {
        "Frame" => parse_frame(node, base),
        "And" => {
            let mut atoms = Vec::new();
            for child in node.element_children() {
                let base = enter(&child, base)?;
                match local_name(&child)? {
                    "formula" => {
                        let inner = single_element(&child, "formula")?;
                        let inner_base = enter(&inner, &base)?;
                        atoms.extend(parse_frame(&inner, &inner_base)?);
                    }
                    "meta" | "id" => {}
                    other => {
                        return Err(RifXmlError::UnexpectedChild {
                            parent: "And",
                            element: other.to_owned(),
                        });
                    }
                }
            }
            Ok(atoms)
        }
        other => Err(RifXmlError::UnexpectedNode {
            position: "conjunction node",
            element: other.to_owned(),
        }),
    }
}

fn parse_frame(frame: &Node<'_, '_>, base: &BaseScope) -> Result<Vec<Atom>, RifXmlError> {
    require(frame, "Frame")?;
    let mut object = None;
    let mut slots = Vec::new();
    for child in frame.element_children() {
        let base = enter(&child, base)?;
        match local_name(&child)? {
            "object" => {
                require_unique_child("Frame", "object", object.is_some())?;
                let inner = single_element(&child, "object")?;
                let inner_base = enter(&inner, &base)?;
                object = Some(parse_term(&inner, &inner_base)?);
            }
            "slot" => slots.push(parse_slot(&child, &base)?),
            "meta" | "id" => {}
            other => {
                return Err(RifXmlError::UnexpectedChild {
                    parent: "Frame",
                    element: other.to_owned(),
                });
            }
        }
    }
    let subject = object.ok_or(RifComponent::FrameObject)?;
    if slots.is_empty() {
        return Err(RifComponent::FrameSlot.into());
    }
    Ok(slots
        .into_iter()
        .map(|(predicate, object)| Atom {
            s: subject.clone(),
            p: predicate,
            o: object,
        })
        .collect())
}

fn parse_slot(slot: &Node<'_, '_>, base: &BaseScope) -> Result<(RifTerm, RifTerm), RifXmlError> {
    let mut children = slot.element_children();
    let predicate_node = children.next().ok_or(RifComponent::SlotPredicate)?;
    let predicate_base = enter(&predicate_node, base)?;
    let predicate = parse_term(&predicate_node, &predicate_base)?;
    let value_node = children.next().ok_or(RifComponent::SlotValue)?;
    let value_base = enter(&value_node, base)?;
    let value = parse_term(&value_node, &value_base)?;
    if children.next().is_some() {
        return Err(RifXmlError::TooManyChildren {
            context: "slot",
            maximum: 2,
            observed_at_least: 3,
        });
    }
    Ok((predicate, value))
}

fn parse_term(node: &Node<'_, '_>, base: &BaseScope) -> Result<RifTerm, RifXmlError> {
    match local_name(node)? {
        // A `Var` names a rule variable, not a resource: it is never an IRI reference.
        "Var" => Ok(RifTerm::Var(trimmed_text_of(node))),
        "Const" => Ok(RifTerm::Const(parse_const(node, base)?)),
        other => Err(RifXmlError::UnexpectedNode {
            position: "term node",
            element: other.to_owned(),
        }),
    }
}

fn parse_const(node: &Node<'_, '_>, base: &BaseScope) -> Result<TermValue, RifXmlError> {
    // `type` is itself IRI-valued, so it resolves too. An absolute one resolves to
    // itself, which is why the RIF/XSD comparisons below are unaffected.
    let kind = iri_ref(node.attribute("type").ok_or(RifComponent::ConstType)?, base)?;
    let text = text_of(node);
    if kind.starts_with(XSD_NS) {
        return parse_xsd_const(text, kind);
    }
    if kind == PLAIN_LITERAL {
        return parse_plain_literal(text);
    }
    let value = purrdf_iri::terminals::trim_ws(&text);
    if kind.strip_prefix(RIF_NS) == Some("iri") {
        // The whole point of the base stack: this IRI becomes a rule-head or rule-body
        // predicate, so a relative one left as authored would silently denote something
        // other than what the document says.
        Ok(TermValue::iri(iri_ref(value, base)?))
    } else if kind.strip_prefix(RIF_NS) == Some("local") {
        Err(RifXmlError::LocalConstant {
            datatype: kind,
            value: value.to_owned(),
        })
    } else {
        Err(RifXmlError::UnsupportedConstant {
            datatype: kind,
            value: value.to_owned(),
        })
    }
}

/// An `xsd:` constant under its datatype's `whiteSpace` facet: `xsd:string` keeps its text,
/// `xsd:normalizedString` replaces whitespace characters and every other known datatype
/// collapses, after which the lexical form must belong to the datatype.
fn parse_xsd_const(text: String, kind: String) -> Result<TermValue, RifXmlError> {
    let Some(datatype) = XsdDatatype::from_iri(&kind) else {
        return parse_xml_name_family_const(text, kind);
    };
    let lexical = match datatype {
        XsdDatatype::String => return Ok(TermValue::typed_literal(text, kind)),
        XsdDatatype::NormalizedString => normalize_whitespace_replace(&text),
        _ => normalize_whitespace_collapse(&text),
    };
    if let Err(cause) = purrdf_xsd::parse(&lexical, datatype) {
        return Err(RifXmlError::InvalidConstant {
            datatype: kind,
            value: text,
            cause,
        });
    }
    Ok(TermValue::typed_literal(lexical, kind))
}

/// The collapse-facet datatypes of RIF DTB §2 that `purrdf-xsd` does not model:
/// `xsd:language`, `xsd:Name`, `xsd:NCName` and `xsd:NMTOKEN`. The text is collapsed and then
/// checked against the datatype's lexical space. Any other `xsd:` IRI keeps its text.
fn parse_xml_name_family_const(text: String, kind: String) -> Result<TermValue, RifXmlError> {
    let lexical = normalize_whitespace_collapse(&text);
    if kind == XSD_LANGUAGE {
        return match purrdf_iri::langtag::validate_xsd_language(&lexical) {
            Ok(()) => Ok(TermValue::typed_literal(lexical, kind)),
            Err(cause) => Err(RifXmlError::InvalidLanguageConstant { value: text, cause }),
        };
    }
    let valid = match kind.as_str() {
        XSD_NAME => purrdf_lex::terminals::is_xml_name(&lexical),
        XSD_NCNAME => purrdf_lex::terminals::is_ncname(&lexical),
        XSD_NMTOKEN => purrdf_lex::terminals::is_xml_nmtoken(&lexical),
        _ => return Ok(TermValue::typed_literal(text, kind)),
    };
    if valid {
        Ok(TermValue::typed_literal(lexical, kind))
    } else {
        Err(RifXmlError::InvalidTokenConstant {
            datatype: kind,
            value: text,
        })
    }
}

fn parse_plain_literal(value: String) -> Result<TermValue, RifXmlError> {
    let Some((lexical, language)) = value.rsplit_once('@') else {
        return Err(RifXmlError::PlainLiteralSeparator { value });
    };
    if language.is_empty() {
        return Ok(TermValue::simple_literal(lexical));
    }
    if let Err(cause) = purrdf_iri::langtag::parse_langtag(language) {
        return Err(RifXmlError::PlainLiteralLanguage { value, cause });
    }
    Ok(TermValue::lang_literal(lexical, language))
}

/// The base in force INSIDE `element`: the enclosing base, rebound when the element
/// carries an `xml:base`.
///
/// The attribute may itself be relative, in which case it resolves against the base
/// already in force (XML Base §3, RFC-3986 §5.1.1) — so a chain of `xml:base` composes
/// down the tree. Borrowing the enclosing scope when there is no `xml:base` keeps the
/// common element free of an allocation; the rebound copy is what scopes the subtree, and
/// dropping it on the way back up is the "pop".
fn enter<'b>(
    element: &Node<'_, '_>,
    enclosing: &'b BaseScope,
) -> Result<Cow<'b, BaseScope>, RifXmlError> {
    let Some(directive) = element.attribute((XML_NS, "base")) else {
        return Ok(Cow::Borrowed(enclosing));
    };
    let mut scoped = enclosing.clone();
    scoped
        .rebind(directive, BaseOrigin::Enclosing)
        .map_err(|cause| RifXmlError::Iri {
            phase: RifIriPhase::ElementBase,
            reference: directive.to_owned(),
            base: enclosing.current().cloned().map(Box::new),
            cause,
        })?;
    Ok(Cow::Owned(scoped))
}

/// Resolve an IRI reference against the base in force.
///
/// RIF-XML admits relative references, so this is [`BaseScope::resolve`]. There is
/// deliberately no "no base, keep the raw text" fallthrough — that is exactly how an
/// unresolved relative IRI would become a rule predicate.
fn iri_ref(value: &str, base: &BaseScope) -> Result<String, RifXmlError> {
    base.resolve(value)
        .map(|iri| iri.as_str().to_owned())
        .map_err(|cause| RifXmlError::Iri {
            phase: RifIriPhase::Reference,
            reference: value.to_owned(),
            base: base.current().cloned().map(Box::new),
            cause,
        })
}

fn ground_fact(atom: Atom) -> Result<Fact, RifXmlError> {
    Ok((const_of(atom.s)?, const_of(atom.p)?, const_of(atom.o)?))
}

fn const_of(term: RifTerm) -> Result<TermValue, RifXmlError> {
    match term {
        RifTerm::Const(value) => Ok(value),
        RifTerm::Var(name) => Err(RifVariableError::GroundFact(name).into()),
    }
}

/// The plan an `Import` directive's graph is closed under.
///
/// Every arm is a rule-table lane, and that is the point: a RIF import is a
/// materialize-and-combine step, so an `OWL-Direct` profile folds to the OWL-RL closure
/// (a sound subset for the atomic combination facts) rather than starting a tableau with
/// no query to direct it, and a `RIF` profile — a rule set this directive does not carry —
/// folds to the identity, exactly as an absent profile does.
fn import_plan(profile: Option<&str>) -> Materialization<'static> {
    match profile.and_then(Regime::from_iri) {
        Some(Regime::OwlDirect | Regime::OwlRl) => Materialization::OwlRl,
        Some(Regime::Rdfs) => Materialization::Rdfs,
        Some(Regime::Rdf) => Materialization::Rdf,
        _ => Materialization::Simple,
    }
}

fn fill_dataset_facts(dataset: &RdfDataset, facts: &mut Vec<Fact>) {
    facts.extend(dataset.quads().filter(|quad| quad.g.is_none()).map(|quad| {
        (
            dataset.term_value(quad.s),
            dataset.term_value(quad.p),
            dataset.term_value(quad.o),
        )
    }));
}

fn local_name<'a>(node: &Node<'a, '_>) -> Result<&'a str, RifXmlError> {
    let tag = node.tag_name();
    match tag.namespace() {
        Some(RIF_NS) => Ok(tag.name()),
        other => Err(RifXmlError::Namespace {
            element: tag.name().to_owned(),
            actual: other.map(str::to_owned),
        }),
    }
}

fn require(node: &Node<'_, '_>, expected: &'static str) -> Result<(), RifXmlError> {
    let actual = local_name(node)?;
    if actual == expected {
        Ok(())
    } else {
        Err(RifXmlError::ExpectedElement {
            expected,
            actual: actual.to_owned(),
        })
    }
}

fn require_unique_child(
    parent: &'static str,
    element: &'static str,
    seen: bool,
) -> Result<(), RifXmlError> {
    if seen {
        return Err(RifXmlError::DuplicateChild { parent, element });
    }
    Ok(())
}

fn single_element<'a, 'input>(
    node: &Node<'a, 'input>,
    parent: &'static str,
) -> Result<Node<'a, 'input>, RifXmlError> {
    let mut children = node.element_children();
    let first = children
        .next()
        .ok_or(RifXmlError::Empty { context: parent })?;
    if children.next().is_some() {
        return Err(RifXmlError::TooManyChildren {
            context: parent,
            maximum: 1,
            observed_at_least: 2,
        });
    }
    Ok(first)
}

fn only_element<'a, 'input>(
    node: &Node<'a, 'input>,
    name: &'static str,
) -> Result<Node<'a, 'input>, RifXmlError> {
    let child = single_element(node, name)?;
    require(&child, name)?;
    Ok(child)
}

fn text_of(node: &Node<'_, '_>) -> String {
    let mut text = String::new();
    for child in node.children().filter(Node::is_text) {
        if let Some(value) = child.text() {
            text.push_str(value);
        }
    }
    text
}

fn trimmed_text_of(node: &Node<'_, '_>) -> String {
    // Trim only the XML whitespace class.
    purrdf_iri::terminals::trim_ws(&text_of(node)).to_owned()
}

#[cfg(test)]
mod tests {
    use purrdf_core::RdfDatasetBuilder;

    use super::*;

    /// The base every relative reference in [`RIF`] is authored against.
    const DOC_BASE: &str = "https://example.org/rules/doc.rif";

    const RIF: &str = r#"<Document xmlns="http://www.w3.org/2007/rif#" xml:base="https://example.org/rules/doc.rif">
  <directive><Import><location>facts.ttl</location><profile>http://www.w3.org/ns/entailment/RDFS</profile></Import></directive>
  <payload><Group><sentence><Frame>
    <object><Const type="http://www.w3.org/2007/rif#iri">https://example.org/s</Const></object>
    <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">https://example.org/p</Const><Const type="http://www.w3.org/2001/XMLSchema#string">value</Const></slot>
  </Frame></sentence></Group></payload>
</Document>"#;

    #[test]
    fn parses_fact_and_leaves_import_to_caller() {
        let parsed = parse_rif_xml(RIF, None).unwrap();
        assert_eq!(parsed.ruleset.facts.len(), 1);
        // The relative `<location>` resolved against the document's `xml:base`; fetching
        // it is still the caller's job, spelling it is not.
        assert_eq!(
            parsed.imports[0].location,
            "https://example.org/rules/facts.ttl"
        );
    }

    #[test]
    fn repeated_semantic_components_are_refused_at_their_parent() {
        let frame = r#"<Frame>
          <object><Var>x</Var></object>
          <slot ordered="yes">
            <Const type="http://www.w3.org/2007/rif#iri">https://example.org/p</Const>
            <Const type="http://www.w3.org/2001/XMLSchema#string">value</Const>
          </slot>
        </Frame>"#;
        let formula =
            format!("<formula><Implies><if>{frame}</if><then>{frame}</then></Implies></formula>");
        let quantified = format!(
            r#"<Document xmlns="{RIF_NS}"><payload><Group><sentence>
            <Forall><declare><Var>x</Var></declare>{formula}</Forall>
            </sentence></Group></payload></Document>"#
        );
        let valid = parse_rif_xml(&quantified, None).expect("a quantified rule has one formula");
        assert_eq!(valid.ruleset.rules.len(), 1);
        assert!(parse_rif_xml(RIF, None).is_ok());

        for (parent, element, xml) in [
            (
                "Document",
                "payload",
                RIF.replace("</Document>", "<payload><Group/></payload></Document>"),
            ),
            (
                "Import",
                "location",
                RIF.replace("</location>", "</location><location>other.ttl</location>"),
            ),
            (
                "Import",
                "profile",
                RIF.replace(
                    "</profile>",
                    "</profile><profile>http://www.w3.org/ns/entailment/RDF</profile>",
                ),
            ),
            (
                "Frame",
                "object",
                RIF.replace(
                    "</object>",
                    r#"</object><object><Const type="http://www.w3.org/2007/rif#iri">https://example.org/other</Const></object>"#,
                ),
            ),
            (
                "Forall",
                "formula",
                quantified.replace("</Forall>", &format!("{formula}</Forall>")),
            ),
        ] {
            let error = parse_rif_xml(&xml, None).expect_err(element);
            assert!(matches!(error, EntailError::RifXml(cause) if matches!(
                cause.as_ref(),
                RifXmlError::DuplicateChild { parent: actual_parent, element: actual_element }
                    if *actual_parent == parent && *actual_element == element
            )));
        }
    }

    fn frame_xml(object: &str, value: &str) -> String {
        format!(
            r#"<Frame><object>{object}</object><slot ordered="yes">
            <Const type="{RIF_NS}iri">https://example.org/p</Const>{value}</slot></Frame>"#
        )
    }

    fn rif_const_iri(local: &str) -> String {
        format!(r#"<Const type="{RIF_NS}iri">https://example.org/{local}</Const>"#)
    }

    fn forall_document(declared: &str, body: &str, head: &str) -> String {
        format!(
            r#"<Document xmlns="{RIF_NS}"><payload><Group><sentence>
            <Forall><declare>{declared}</declare><formula><Implies>
            <if>{body}</if><then>{head}</then></Implies></formula></Forall>
            </sentence></Group></payload></Document>"#
        )
    }

    fn closure_facts(text: &str, source: &RdfDataset) -> Vec<(TermValue, TermValue, TermValue)> {
        let parsed = parse_rif_xml(text, None).expect("valid RIF");
        let (closure, _) =
            materialize(source, Materialization::Rif(&parsed.ruleset)).expect("materialize RIF");
        let mut facts = Vec::new();
        fill_dataset_facts(&closure, &mut facts);
        facts
    }

    #[test]
    fn quantified_empty_premise_asserts_its_head_and_a_premise_still_gates_it() {
        let head = frame_xml(&rif_const_iri("a"), &rif_const_iri("b"));
        let empty = forall_document("<Var>x</Var>", "<And/>", &head);
        let source = RdfDatasetBuilder::new().freeze().expect("empty source");
        let derived = [(
            TermValue::iri("https://example.org/a"),
            TermValue::iri("https://example.org/p"),
            TermValue::iri("https://example.org/b"),
        )];
        assert_eq!(closure_facts(&empty, &source), derived);

        let gated = forall_document(
            "<Var>x</Var>",
            &frame_xml("<Var>x</Var>", &rif_const_iri("c")),
            &head,
        );
        assert_eq!(closure_facts(&gated, &source).len(), 0);
    }

    #[test]
    fn variables_must_be_declared_by_their_forall() {
        let body = frame_xml("<Var>x</Var>", "<Var>y</Var>");
        let head = frame_xml("<Var>x</Var>", "<Var>y</Var>");
        let undeclared = forall_document("<Var>x</Var>", &body, &head);
        let error = parse_rif_xml(&undeclared, None).expect_err("?y is not declared");
        assert!(matches!(error, EntailError::RifXml(cause) if matches!(
            cause.as_ref(), RifXmlError::Variable(RifVariableError::Undeclared(name)) if name == "y"
        )));
        let constant = forall_document(&rif_const_iri("x"), &body, &head);
        let error = parse_rif_xml(&constant, None).expect_err("declare holds only variables");
        assert!(matches!(error, EntailError::RifXml(cause) if matches!(
            cause.as_ref(), RifXmlError::UnexpectedNode { position: "declare", element } if element == "Const"
        )));
        let declared = forall_document("<Var>x</Var><Var>y</Var>", &body, &head);
        assert_eq!(
            parse_rif_xml(&declared, None)
                .expect("both declared")
                .ruleset
                .rules
                .len(),
            1
        );
    }

    #[test]
    fn xsd_constants_follow_their_whitespace_facet() {
        let xsd = |name: &str, text: &str| {
            let value =
                format!(r#"<Const type="http://www.w3.org/2001/XMLSchema#{name}">{text}</Const>"#);
            format!(
                r#"<Document xmlns="{RIF_NS}"><payload><Group><sentence>{}</sentence></Group></payload></Document>"#,
                frame_xml(&rif_const_iri("a"), &value)
            )
        };
        let object =
            |text: &str| parse_rif_xml(text, None).map(|parsed| parsed.ruleset.facts[0].2.clone());
        assert_eq!(
            object(&xsd("integer", " \n 5 ")).expect("collapsed integer"),
            TermValue::typed_literal("5", purrdf_xsd::datatype::XSD_INTEGER)
        );
        assert_eq!(
            object(&xsd("string", " a ")).expect("string keeps its spaces"),
            TermValue::typed_literal(" a ", purrdf_xsd::datatype::XSD_STRING)
        );
        let error = object(&xsd("integer", "5x")).expect_err("not an integer");
        assert!(matches!(error, EntailError::RifXml(cause) if matches!(
            cause.as_ref(), RifXmlError::InvalidConstant { value, .. } if value == "5x"
        )));
    }

    #[test]
    fn xml_name_family_constants_collapse_and_check_their_lexical_space() {
        let object = |name: &str, text: &str| {
            let value =
                format!(r#"<Const type="http://www.w3.org/2001/XMLSchema#{name}">{text}</Const>"#);
            let xml = format!(
                r#"<Document xmlns="{RIF_NS}"><payload><Group><sentence>{}</sentence></Group></payload></Document>"#,
                frame_xml(&rif_const_iri("a"), &value)
            );
            parse_rif_xml(&xml, None).map(|parsed| parsed.ruleset.facts[0].2.clone())
        };
        for (name, padded, collapsed, refused) in [
            ("language", " en \n", "en", "en us"),
            ("Name", " a:b ", "a:b", "1a"),
            ("NCName", " a.b ", "a.b", "a:b"),
            ("NMTOKEN", " 1a:b ", "1a:b", "a b"),
        ] {
            assert_eq!(
                object(name, padded).expect("collapsed and valid"),
                TermValue::typed_literal(
                    collapsed,
                    format!("http://www.w3.org/2001/XMLSchema#{name}")
                ),
                "{name}"
            );
            let EntailError::RifXml(cause) =
                object(name, refused).expect_err("outside the lexical space")
            else {
                panic!("{name}: expected a RIF XML refusal");
            };
            if name == "language" {
                let RifXmlError::InvalidLanguageConstant {
                    value,
                    cause: native,
                } = cause.as_ref()
                else {
                    panic!("language: expected InvalidLanguageConstant");
                };
                assert_eq!(value, refused);
                let record = purrdf_testkit::error_capture::Capture::read(cause.as_ref());
                assert_eq!(record.code, "rif-xml-invalid-language-constant");
                assert_eq!(record.child("cause").code, "xsd-language-shape");
                assert_eq!(
                    std::error::Error::source(cause.as_ref()).and_then(|source| {
                        source.downcast_ref::<purrdf_iri::langtag::XsdLanguageError>()
                    }),
                    Some(native)
                );
            } else {
                assert!(
                    matches!(
                        cause.as_ref(),
                        RifXmlError::InvalidTokenConstant { value, .. } if value == refused
                    ),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn materialization_preserves_constant_literal_whitespace() {
        let xml = RIF
            .replace(">value<", "> val<!--formatting--><![CDATA[ue]]>&#x9; <")
            .replace(
                ">https://example.org/s<",
                "> https://example.org/<!--formatting-->s <",
            );
        let parsed = parse_rif_xml(&xml, None).expect("literal and IRI constants");
        let source = RdfDatasetBuilder::new().freeze().expect("empty RDF source");
        let (closure, _) =
            materialize(&source, Materialization::Rif(&parsed.ruleset)).expect("materialize RIF");
        let mut facts = Vec::new();
        fill_dataset_facts(&closure, &mut facts);
        assert_eq!(
            facts,
            [(
                TermValue::iri("https://example.org/s"),
                TermValue::iri("https://example.org/p"),
                TermValue::typed_literal(" value\t ", purrdf_xsd::datatype::XSD_STRING),
            )]
        );
    }

    #[test]
    fn plain_literal_constants_match_rdf_language_tags_and_emit_native_terms() {
        use purrdf_core::RdfLiteral;

        let frame = |predicate, value| {
            format!(
                r#"<Frame><object><Var>s</Var></object><slot ordered="yes">
                <Const type="{RIF_NS}iri">https://example.org/{predicate}</Const>
                <Const type="{PLAIN_LITERAL}" xml:lang="de">{value}</Const>
                </slot></Frame>"#
            )
        };
        let body = frame("label", " contact@example.org @EN-us");
        let plain = frame("status", "ready@");
        let tagged = frame("description", "@FR");
        let xml = format!(
            r#"<Document xmlns="{RIF_NS}"><payload><Group><sentence>
            <Forall><declare><Var>s</Var></declare><formula><Implies>
            <if>{body}</if><then><And><formula>{plain}</formula><formula>{tagged}</formula></And></then>
            </Implies></formula></Forall></sentence></Group></payload></Document>"#
        );
        let parsed = parse_rif_xml(&xml, None).expect("RIF plain literals");

        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("https://example.org/label").unwrap();
        for (subject, language) in [("matching", "en-US"), ("other", "fr")] {
            let subject = builder
                .intern_iri(&format!("https://example.org/{subject}"))
                .unwrap();
            let object = builder
                .intern_literal(RdfLiteral::language_tagged(
                    " contact@example.org ",
                    language,
                ))
                .unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        let source = builder.freeze().unwrap();
        let (closure, _) =
            materialize(&source, Materialization::Rif(&parsed.ruleset)).expect("materialize RIF");
        let mut facts = Vec::new();
        fill_dataset_facts(&closure, &mut facts);
        assert_eq!(facts.len(), 4);
        for (predicate, object) in [
            ("status", TermValue::simple_literal("ready")),
            ("description", TermValue::lang_literal("", "fr")),
        ] {
            assert!(facts.contains(&(
                TermValue::iri("https://example.org/matching"),
                TermValue::iri(format!("https://example.org/{predicate}")),
                object,
            )));
        }
    }

    #[test]
    fn malformed_plain_literals_keep_original_text_and_language_failure() {
        use purrdf_iri::langtag::LanguageTagError;

        let doc = |value: &str| {
            RIF.replace(purrdf_xsd::datatype::XSD_STRING, PLAIN_LITERAL)
                .replace(">value<", &format!(">{value}<"))
        };
        for language in ["en-US", "en-x-test", "zh-min-nan"] {
            let valid = parse_rif_xml(&doc(&format!("value@{language}")), None)
                .expect("a well-formed langtag");
            assert_eq!(
                valid.ruleset.facts[0].2,
                TermValue::lang_literal("value", language)
            );
        }
        let error = parse_rif_xml(&doc("value"), None).expect_err("missing @");
        assert!(matches!(error, EntailError::RifXml(error) if matches!(
            error.as_ref(), RifXmlError::PlainLiteralSeparator { value } if value == "value"
        )));
        for (lexical, expected) in [
            ("value@en--US", LanguageTagError::SubtagLengthZero),
            (
                "value@x-test",
                LanguageTagError::LanguageProductionUnmatched,
            ),
            (
                "value@i-klingon",
                LanguageTagError::LanguageProductionUnmatched,
            ),
        ] {
            let error = parse_rif_xml(&doc(lexical), None).expect_err("invalid langtag");
            assert!(matches!(error, EntailError::RifXml(error) if matches!(
                error.as_ref(),
                RifXmlError::PlainLiteralLanguage { value, cause }
                    if value == lexical && *cause == expected
            )));
        }
    }

    #[test]
    fn ground_implications_materialize_an_empty_premise_and_its_consequences() {
        let text = r#"<Document xmlns="http://www.w3.org/2007/rif#" xml:base="https://example.org/">
  <payload><Group>
    <sentence><Implies>
      <if><Frame>
        <object><Const type="http://www.w3.org/2007/rif#iri">subject</Const></object>
        <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">premise</Const><Const type="http://www.w3.org/2007/rif#iri">value</Const></slot>
      </Frame></if>
      <then><Frame>
        <object><Const type="http://www.w3.org/2007/rif#iri">subject</Const></object>
        <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">conclusion</Const><Const type="http://www.w3.org/2007/rif#iri">value</Const></slot>
      </Frame></then>
    </Implies></sentence>
    <sentence><Implies>
      <if><And/></if>
      <then><Frame>
        <object><Const type="http://www.w3.org/2007/rif#iri">subject</Const></object>
        <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">premise</Const><Const type="http://www.w3.org/2007/rif#iri">value</Const></slot>
      </Frame></then>
    </Implies></sentence>
  </Group></payload>
</Document>"#;
        let ds = RdfDatasetBuilder::new().freeze().expect("empty RDF source");
        let parsed = parse_rif_xml(text, None).expect("ground frame implications are valid");
        let (closure, _) =
            materialize(&ds, Materialization::Rif(&parsed.ruleset)).expect("materialize RIF");
        let mut facts = Vec::new();
        fill_dataset_facts(&closure, &mut facts);
        assert_eq!(facts.len(), 2);
        for predicate in ["premise", "conclusion"] {
            assert!(facts.contains(&(
                TermValue::iri("https://example.org/subject"),
                TermValue::iri(format!("https://example.org/{predicate}")),
                TermValue::iri("https://example.org/value"),
            )));
        }

        let missing = text.replacen(">premise</Const>", ">missing</Const>", 1);
        let parsed = parse_rif_xml(&missing, None).expect("a ground rule may have no match");
        let (closure, _) =
            materialize(&ds, Materialization::Rif(&parsed.ruleset)).expect("materialize RIF");
        facts.clear();
        fill_dataset_facts(&closure, &mut facts);
        assert_eq!(
            facts,
            [(
                TermValue::iri("https://example.org/subject"),
                TermValue::iri("https://example.org/premise"),
                TermValue::iri("https://example.org/value"),
            )]
        );

        let variable = text.replacen(
            r#"<Const type="http://www.w3.org/2007/rif#iri">subject</Const>"#,
            "<Var>subject</Var>",
            1,
        );
        let error = parse_rif_xml(&variable, None).expect_err("a free variable requires Forall");
        assert!(matches!(error, EntailError::RifXml(cause) if matches!(
            cause.as_ref(), RifXmlError::Variable(RifVariableError::Unquantified(name))
                if name == "subject"
        )));

        for (context, closing, duplicate) in [
            ("if", "</if>", "</if><if><And/></if>"),
            ("then", "</then>", "</then><then><And/></then>"),
        ] {
            let invalid = text.replacen(closing, duplicate, 1);
            let error = parse_rif_xml(&invalid, None).expect_err("each side occurs once");
            assert!(matches!(error, EntailError::RifXml(cause) if matches!(
                cause.as_ref(),
                RifXmlError::DuplicateChild { parent: "Implies", element: original }
                    if *original == context
            )));
        }
    }

    #[test]
    fn xml_base_governs_iri_valued_content() {
        // `xml:base` on the document element, a nested `xml:base` on the payload that is
        // ITSELF relative (so it composes), and a relative `rif:iri` predicate under it.
        let text = r#"<Document xmlns="http://www.w3.org/2007/rif#" xml:base="https://example.org/rules/doc.rif">
  <payload xml:base="vocab/"><Group><sentence><Frame>
    <object><Const type="http://www.w3.org/2007/rif#iri">subject</Const></object>
    <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">predicate</Const><Const type="http://www.w3.org/2007/rif#iri">object</Const></slot>
  </Frame></sentence></Group></payload>
</Document>"#;
        let parsed = parse_rif_xml(text, None).unwrap();
        assert_eq!(
            parsed.ruleset.facts,
            vec![(
                TermValue::iri("https://example.org/rules/vocab/subject"),
                TermValue::iri("https://example.org/rules/vocab/predicate"),
                TermValue::iri("https://example.org/rules/vocab/object"),
            )]
        );
    }

    #[test]
    fn a_nested_group_keeps_sentence_order_and_its_own_xml_base() {
        let text = r#"<Document xmlns="http://www.w3.org/2007/rif#" xml:base="https://example.org/a/">
  <payload><Group>
    <sentence xml:base="https://example.org/b/"><Group xml:base="nested/">
      <sentence><Frame>
        <object><Const type="http://www.w3.org/2007/rif#iri">s</Const></object>
        <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">p</Const><Const type="http://www.w3.org/2007/rif#iri">o</Const></slot>
      </Frame></sentence>
    </Group></sentence>
    <sentence><Frame>
      <object><Const type="http://www.w3.org/2007/rif#iri">s</Const></object>
      <slot ordered="yes"><Const type="http://www.w3.org/2007/rif#iri">p</Const><Const type="http://www.w3.org/2007/rif#iri">o</Const></slot>
    </Frame></sentence>
  </Group></payload>
</Document>"#;
        let parsed = parse_rif_xml(text, None).unwrap();
        assert_eq!(parsed.ruleset.facts.len(), 2);
        assert_eq!(
            parsed.ruleset.facts[0].0,
            TermValue::iri("https://example.org/b/nested/s")
        );
        assert_eq!(
            parsed.ruleset.facts[1].0,
            TermValue::iri("https://example.org/a/s")
        );
    }

    #[test]
    fn the_caller_base_resolves_a_document_with_no_xml_base() {
        let text = RIF.replace(&format!(" xml:base=\"{DOC_BASE}\""), "");
        let parsed = parse_rif_xml(&text, Some(DOC_BASE)).unwrap();
        assert_eq!(
            parsed.imports[0].location,
            "https://example.org/rules/facts.ttl"
        );
    }

    #[test]
    fn an_in_document_xml_base_outranks_the_caller_base() {
        // RFC-3986 §5.1.1 beats §5.1.2: the document's own directive wins.
        let parsed = parse_rif_xml(RIF, Some("https://other.example/elsewhere/")).unwrap();
        assert_eq!(
            parsed.imports[0].location,
            "https://example.org/rules/facts.ttl"
        );
    }

    #[test]
    fn a_relative_iri_with_no_base_in_scope_is_a_hard_error() {
        let text = RIF.replace(&format!(" xml:base=\"{DOC_BASE}\""), "");
        let error = parse_rif_xml(&text, None).expect_err("no base can resolve `facts.ttl`");
        let EntailError::RifXml(original) = error else {
            panic!("expected a native RIF document refusal");
        };
        assert!(matches!(original.as_ref(), RifXmlError::Iri {
                phase: RifIriPhase::Reference, reference, base: None, cause,
            } if reference == "facts.ttl" && cause.diagnostic_code() == "iri-relative-no-base"));
    }

    #[test]
    fn a_non_absolute_caller_base_is_refused_at_the_boundary() {
        let error = parse_rif_xml(RIF, Some("/not/absolute")).expect_err("a base must be absolute");
        assert!(matches!(error, EntailError::RifXml(original)
            if matches!(original.as_ref(), RifXmlError::Iri {
                phase: RifIriPhase::CallerBase, reference, base: None, ..
            } if reference == "/not/absolute")));
    }

    #[test]
    fn rejects_unknown_construct() {
        let text = RIF
            .replace("<Frame>", "<Atom>")
            .replace("</Frame>", "</Atom>");
        assert!(matches!(
            parse_rif_xml(&text, None),
            Err(EntailError::RifXml(original))
                if matches!(original.as_ref(), RifXmlError::UnexpectedNode {
                    position: "sentence body", element,
                } if element == "Atom")
        ));
    }

    #[test]
    fn accepts_rif_metadata_without_interpreting_it() {
        let text = RIF
            .replace("<Group>", "<Group><meta/><behavior/>")
            .replace("<Frame>", "<Frame><id/><meta/>")
            .replacen("<directive>", "<id/><directive>", 1);
        let parsed = parse_rif_xml(&text, None).unwrap();
        assert_eq!(parsed.ruleset.facts.len(), 1);
    }

    #[test]
    fn expands_internal_entities_and_refuses_external_ones() {
        // The W3C RIF documents spell their namespaces through internal entities.
        let internal = RIF
            .replacen(
                "<Document xmlns=\"http://www.w3.org/2007/rif#\"",
                "<!DOCTYPE Document [<!ENTITY rif \"http://www.w3.org/2007/rif#\">\
                 <!ENTITY xs \"http://www.w3.org/2001/XMLSchema#\">]><Document xmlns=\"&rif;\"",
                1,
            )
            .replace(
                "type=\"http://www.w3.org/2001/XMLSchema#string\"",
                "type=\"&xs;string\"",
            );
        assert_ne!(
            internal, RIF,
            "the fixture spells its namespaces through entities"
        );
        assert_eq!(
            parse_rif_xml(&internal, None).unwrap(),
            parse_rif_xml(RIF, None).unwrap(),
            "an internal entity reads as its replacement text"
        );
        // An external entity would be a fetch: a reference to one is refused, and so is a
        // document naming an external subset (its declarations would go unapplied). The
        // neighbour that only declares an external entity, referencing nothing, is read.
        let declared = "<!DOCTYPE Document [<!ENTITY x SYSTEM \"https://example.org/x\">]>";
        let referenced = RIF
            .replacen("<Document", &format!("{declared}<Document"), 1)
            .replace(">value<", ">&x;<");
        assert_ne!(referenced, RIF);
        assert!(matches!(
            parse_rif_xml(&referenced, None),
            Err(EntailError::RifXml(original))
                if matches!(original.as_ref(), RifXmlError::Xml { cause, .. }
                    if matches!(cause.kind(), purrdf_lex::xml::XmlErrorKind::ExternalEntity))
        ));
        let text = RIF.replacen("<Document", &format!("{declared}<Document"), 1);
        assert_eq!(
            parse_rif_xml(&text, None).unwrap(),
            parse_rif_xml(RIF, None).unwrap()
        );
        let subset = RIF.replacen(
            "<Document",
            "<!DOCTYPE Document SYSTEM \"https://example.org/rif.dtd\"><Document",
            1,
        );
        assert!(matches!(
            parse_rif_xml(&subset, None),
            Err(EntailError::RifXml(original))
                if matches!(original.as_ref(), RifXmlError::ExternalDeclarations)
        ));
    }

    #[test]
    fn resolves_imports_and_merges_default_graph_facts() {
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri("https://example.org/imported").unwrap();
        let predicate = builder.intern_iri("https://example.org/p").unwrap();
        let object = builder.intern_iri("https://example.org/o").unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
        let imported = builder.freeze().unwrap();

        let parsed = parse_rif_xml(RIF, None).unwrap();
        let ruleset = resolve_rif_imports(parsed, |_| Ok(Arc::clone(&imported))).unwrap();
        assert!(ruleset.facts.iter().any(|fact| {
            fact == &(
                TermValue::iri("https://example.org/imported"),
                TermValue::iri("https://example.org/p"),
                TermValue::iri("https://example.org/o"),
            )
        }));
    }

    #[test]
    fn maps_import_profiles_to_rule_table_lanes() {
        let profile = |name: &str| Some(format!("http://www.w3.org/ns/entailment/{name}"));
        for (name, expected) in [
            ("OWL-Direct", Regime::OwlRl),
            ("OWL-RL", Regime::OwlRl),
            ("RDFS", Regime::Rdfs),
            ("RDF", Regime::Rdf),
            ("Simple", Regime::Simple),
            ("RIF", Regime::Simple),
        ] {
            let value = profile(name);
            assert_eq!(import_plan(value.as_deref()).regime(), expected);
        }
        assert_eq!(import_plan(None).regime(), Regime::Simple);
    }
}
