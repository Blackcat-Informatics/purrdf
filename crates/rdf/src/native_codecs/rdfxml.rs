// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! First-party RDF/XML codec (W3C RDF 1.1 / RDF-XML grammar) — .
//!
//! This module REPLACES the external purrdf-gts `rdf_codecs::{from_rdf_xml,
//! to_rdf_xml}` codecs (the first-party mandate: RDF/XML must NOT be parsed or
//! serialized via the external crate). It implements the RDF/XML production rules
//! in-repo on top of the workspace's one XML reader ([`purrdf_lex::xml`]), parsing straight into the
//! frozen [`RdfDataset`](crate::RdfDataset) IR (via the shared
//! [`fold_statement_layer`](super::parse::fold_statement_layer)) and serializing from
//! the first-party [`SerGraph`](super::ser_model::SerGraph). It is fully purrdf-gts
//! free; byte-identity with the purrdf-gts path that produced the conformance and
//! regenerate corpora is held by the W3C RDF/XML suite + canonical round-trip tests.
//!
//! ## Parse: XML → frozen IR through the shared statement-layer fold
//!
//! The parser walks the grammar accumulating first-party `(subject, predicate, object)`
//! rows ([`XmlRow`] over [`XmlTerm`]): base triples, classic RDF-1.0 reification as
//! PLAIN quads (`rdf:type rdf:Statement` / `rdf:subject` / `rdf:predicate` /
//! `rdf:object`), and RDF-1.2 reifiers as `<reifier> rdf:reifies <<( s p o )>>` rows
//! (object = [`XmlTerm::Triple`]). A final pass interns each row into a
//! [`RdfDatasetBuilder`] and hands the resulting [`FoldRow`]s to
//! [`fold_statement_layer`](super::parse::fold_statement_layer) — pass 1 binds the
//! `rdf:reifies` rows as reifiers, pass 2 keeps everything else (incl. classic
//! reification) as base quads — then freezes. No intermediate GTS graph.
//!
//! ## Grammar coverage
//!
//! `rdf:RDF` root, `rdf:Description`, typed-node elements, property elements,
//! `rdf:about`/`rdf:resource`/`rdf:ID`/`rdf:nodeID`, property attributes,
//! `rdf:datatype`, `xml:lang`, `its:dir` (RDF 1.2 base direction),
//! `rdf:parseType="Resource"|"Literal"|"Collection"|"Triple"`, RDF 1.0 `rdf:ID`
//! reification, RDF 1.2 `rdf:annotation`/`rdf:annotationNodeID` reifiers, list
//! expansion, node/property striping, base-IRI resolution, and `xmlns` prefix
//! scoping.

use super::syntax::{CodecName, check_language_tag, element_text};
use purrdf_core::sink::{TextOut, TextSink};
use purrdf_core::xml_escape::Context;
use purrdf_iri::terminals;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use purrdf_core::collections::{ListVocab, build_rdf_list};
use purrdf_lex::xml::{Attribute, Node};

use super::codec::RdfCodec;
use super::parse::{FoldNode, FoldRow, RDF_REIFIES as RDF_REIFIES_IRI, fold_statement_layer};
use super::ser_model::{
    ReifierIndex, SerGraph, SerTermKind, deterministic_blank_label_with_prefix,
};
use super::text_parse::LineParseMode;
use crate::nesting::{XmlReadError, parse_xml};
use crate::{RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfLiteral, RdfTextDirection, TermId};
use purrdf_core::blank_label::{LabelAlphabet, is_valid_label};
use purrdf_core::cdt_blank::BlankBinding;

/// The RDF/XML codec: a standalone (non-line-family) [`RdfCodec`] over the in-repo W3C
/// RDF/XML grammar. RDF/XML is treated as star-INcapable under the transcode loss
/// contract (`*→rdfxml` is `rdf12-star-unrepresentable`), and its parser carries no
/// span-recording tokenizer.
pub(super) struct RdfXmlCodec;

impl RdfCodec for RdfXmlCodec {
    fn parse(
        &self,
        text: &str,
        base: &mut purrdf_iri::BaseScope,
        _mode: LineParseMode,
        census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
        super::parse::parse_rdfxml_without_panicking(
            text,
            base,
            None,
            census,
            super::SyntaxProfile::Rdf12,
        )
    }

    fn serialize_into(
        &self,
        graph: &SerGraph,
        out: &mut TextSink<'_>,
    ) -> Result<(), RdfDiagnostic> {
        // Emitted subject by subject after two pre-passes: a grouping index, and the
        // namespace collection XML genuinely requires up front because every `xmlns:`
        // declaration lands on the root element. Both hold IDENTIFIERS and prefixes,
        // not document text, so neither is the output allocation — and removing the
        // output allocation is independent of them.
        write_rdfxml(graph, out)
    }
}

use purrdf_iri::vocab::its::NS as ITS_NS;
use purrdf_iri::vocab::rdf::NS as RDF_NS;
use purrdf_iri::vocab::xml::NS as XML_NS;
use purrdf_xsd::datatype::XSD_NS;

/// This codec's name, which its diagnostics lead with.
const RDF_XML: CodecName = CodecName("RDF/XML");

const RDF_DESCRIPTION: &str = "Description";
const RDF_ABOUT: &str = "about";
const RDF_ID: &str = "ID";
const RDF_NODE_ID: &str = "nodeID";
const RDF_RESOURCE: &str = "resource";
const RDF_DATATYPE: &str = "datatype";
const RDF_PARSE_TYPE: &str = "parseType";
const RDF_TYPE: &str = "type";
const RDF_VERSION: &str = "version";
const RDF_ANNOTATION: &str = "annotation";
const RDF_ANNOTATION_NODE_ID: &str = "annotationNodeID";
const RDF_FIRST: &str = "first";
const RDF_REST: &str = "rest";
const RDF_NIL: &str = "nil";
const RDF_STATEMENT: &str = "Statement";
const RDF_SUBJECT: &str = "subject";
const RDF_PREDICATE: &str = "predicate";
const RDF_OBJECT: &str = "object";
const RDF_XML_LITERAL: &str = "XMLLiteral";
const XML_BASE: &str = "base";
const XML_LANG: &str = "lang";
const ITS_DIR: &str = "dir";
const ITS_VERSION: &str = "version";

// ───────────────────────────────────────────────────────────────────────────────
// First-party RDF/XML term + row model (the parser's in-memory accumulation)
// ───────────────────────────────────────────────────────────────────────────────

/// A first-party RDF term the parser accumulates before interning into the IR.
#[derive(Clone, Debug)]
enum XmlTerm {
    Iri(String),
    Blank(String),
    Literal(RdfLiteral),
    Triple(Box<(Self, Self, Self)>),
}

/// A subject / object node: an IRI or a blank node (never a literal / triple in
/// subject position).
#[derive(Clone, Debug)]
enum XmlNode {
    Iri(String),
    Blank(String),
}

impl From<XmlNode> for XmlTerm {
    fn from(node: XmlNode) -> Self {
        match node {
            XmlNode::Iri(iri) => Self::Iri(iri),
            XmlNode::Blank(label) => Self::Blank(label),
        }
    }
}

/// One asserted `(subject, predicate, object)` triple, default-graph only (RDF/XML is a
/// single-graph syntax). The `predicate` is its IRI string.
struct XmlRow {
    subject: XmlTerm,
    predicate: String,
    object: XmlTerm,
}

// ───────────────────────────────────────────────────────────────────────────────
// Parse: RDF/XML text → frozen RdfDataset IR (via the shared statement-layer fold)
// ───────────────────────────────────────────────────────────────────────────────

/// Parse RDF/XML `text` into a frozen [`RdfDataset`] applying the W3C RDF/XML grammar.
/// `base_iri` is the document base for relative-IRI / `rdf:ID` resolution.
///
/// The parser accumulates first-party [`XmlRow`]s — base triples, classic RDF-1.0
/// reification as plain quads, and RDF-1.2 reifiers as `rdf:reifies` rows — then interns
/// each into a [`RdfDatasetBuilder`] and folds them through the shared
/// [`fold_statement_layer`], identically to the line/Turtle-family path.
///
/// `base` is `&mut`: `xml:base` on the ROOT element establishes the document base, so on
/// return the scope holds the base in force at the end of the document. `xml:base` deeper
/// in the tree is subtree-scoped and has popped by then, which is exactly right — a base
/// that governed one element never governed the document.
///
/// The document's namespace declarations are also written into `namespaces` when it
/// is `Some` (see [`declared_namespaces`]); `None` — the hot path — walks nothing
/// extra.
#[cfg(test)]
fn parse_rdfxml_document(
    text: &str,
    base: &mut purrdf_iri::BaseScope,
    namespaces: Option<&mut Vec<(String, String)>>,
) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    parse_rdfxml_document_observed(text, base, namespaces, None, super::SyntaxProfile::Rdf12)
}

pub(super) fn parse_rdfxml_document_observed(
    text: &str,
    base: &mut purrdf_iri::BaseScope,
    namespaces: Option<&mut Vec<(String, String)>>,
    census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    syntax: super::SyntaxProfile,
) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    // The reader refuses element nesting past the parser limit, and that is also what
    // bounds the walk below: the tree it descends came from this very call, so its element
    // nesting is bounded and it needs no depth counter of its own.
    let document = parse_xml(text).map_err(|error| match error {
        XmlReadError::TooDeep(depth) => RDF_XML.parse_err(format!(
            "element nesting reaches {depth} levels, past the parser limit"
        )),
        XmlReadError::DeclarationsUnread => RDF_XML.parse_err(XmlReadError::UNREAD_MESSAGE),
        XmlReadError::Malformed(error) => RDF_XML.parse_err(error.to_string()),
    })?;
    if syntax == super::SyntaxProfile::Rdf11 {
        check_rdf11(text, document.root_element())?;
    }
    let mut parser = RdfXmlParser {
        rows: Vec::new(),
        bnode_counter: 0,
        collection_counter: 0,
    };
    let context = ParseContext {
        base: base.clone(),
        ..Default::default()
    };
    *base = parser.parse_document(document.root_element(), &context)?;
    let dataset = parser.freeze(census)?;
    if let Some(namespaces) = namespaces {
        *namespaces = declared_namespaces(document.root_element());
    }
    Ok(dataset)
}

/// Check resolved names and skip literal content.
fn check_rdf11(source: &str, root: Node<'_, '_>) -> Result<(), RdfDiagnostic> {
    use super::RdfProduction;
    use purrdf_lex::allocation::{Memory, Resident};
    let mut pending = Vec::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    memory.push(&mut pending, root)?;
    while let Some(element) = pending.pop() {
        for attr in element.attributes() {
            let production = match (attr.namespace(), attr.name()) {
                (Some(RDF_NS), RDF_VERSION) => RdfProduction::VersionDirective,
                (Some(ITS_NS), ITS_DIR) => RdfProduction::BaseDirection,
                (Some(RDF_NS), RDF_ANNOTATION | RDF_ANNOTATION_NODE_ID) => {
                    RdfProduction::Annotation
                }
                (Some(RDF_NS), RDF_PARSE_TYPE) if attr.value() == "Triple" => {
                    RdfProduction::TripleTerm
                }
                _ => continue,
            };
            return Err(production.in_source(source, attr.offset()));
        }
        if attr_rdf(element, RDF_PARSE_TYPE) != Some("Literal") {
            for child in element.children().filter(Node::is_element).rev() {
                memory.push(&mut pending, child)?;
            }
        }
    }
    Ok(())
}

/// The `xmlns` declarations of an RDF/XML document, as the XML parser resolved them:
/// one `(prefix, namespace)` pair per prefix, sorted by prefix, bound to the namespace
/// of its LAST declaration in document order — the shape Turtle's `@prefix` map takes.
///
/// * **Declarations, not text.** Namespaces come from the XML parser's own scoping of
///   each element, so `xmlns:evil="…"` inside element content or an attribute value
///   is character data and never appears.
/// * **Not the literal.** The content of an `rdf:parseType="Literal"` property is the
///   literal's value, so declarations on the elements inside it are part of that
///   value and are not reported; those on the property element itself are.
/// * **A declaration is a change of scope.** An element declares a prefix when its
///   in-scope namespace for it differs from its parent's (or the parent has none). An
///   `xmlns:p` restating the binding already in scope changes nothing and is not
///   counted, since the XML parser resolves it to the same scope as no declaration.
/// * **The default namespace** (`xmlns="…"`) is reported under the empty prefix `""`,
///   as Turtle reports `@prefix : <…>`. `xmlns=""` undeclares it, so a document whose
///   last word on the default namespace is `xmlns=""` reports none.
/// * The reserved `xml` prefix is predeclared by XML itself and is never reported.
fn declared_namespaces(root: Node<'_, '_>) -> Vec<(String, String)> {
    let mut last: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut pending: Vec<(Node<'_, '_>, Option<Node<'_, '_>>)> = vec![(root, None)];
    // Document order: a stack popped depth-first, children pushed in reverse.
    while let Some((element, parent)) = pending.pop() {
        for namespace in element.namespaces() {
            let uri = namespace.uri();
            if namespace.name() == Some("xml") || uri == XML_NS {
                continue;
            }
            let inherited = parent.and_then(|p| p.lookup_namespace_uri(namespace.name()));
            if inherited == Some(uri) {
                continue;
            }
            let prefix = namespace.name().unwrap_or_default().to_owned();
            last.insert(prefix, (!uri.is_empty()).then(|| uri.to_owned()));
        }
        if attr_rdf(element, RDF_PARSE_TYPE) == Some("Literal") {
            continue;
        }
        for child in element.children().filter(Node::is_element).rev() {
            pending.push((child, Some(element)));
        }
    }
    last.into_iter()
        .filter_map(|(prefix, uri)| uri.map(|uri| (prefix, uri)))
        .collect()
}

#[derive(Clone, Debug, Default)]
struct ParseContext {
    /// The base IRIs in scope for this element. `xml:base` on an element rebinds it
    /// for that element's subtree only, which falls out of the per-child clone.
    base: purrdf_iri::BaseScope,
    language: Option<String>,
    direction: Option<RdfTextDirection>,
    /// `rdf:version="1.2"` declared on this element or an ancestor: gates the RDF 1.2
    /// features (triple terms via `parseType="Triple"`, ITS base direction).
    rdf_version_12: bool,
    /// `its:version` declared (ITS 2.0 processing mode).
    its_version: bool,
}

impl ParseContext {
    fn for_child(&self, element: Node<'_, '_>) -> Result<Self, RdfDiagnostic> {
        let mut next = self.clone();
        // Version flags are sticky once declared on any ancestor.
        if attr_rdf(element, RDF_VERSION) == Some("1.2") {
            next.rdf_version_12 = true;
        }
        if attr_its(element, ITS_VERSION).is_some() {
            next.its_version = true;
        }
        if let Some(base) = attr_xml(element, XML_BASE) {
            // XML Base: the attribute may itself be relative, in which case it resolves
            // against the base in force on the parent element (RFC-3986 5.1.1).
            next.base
                .rebind(base, purrdf_iri::BaseOrigin::Enclosing)
                .map_err(|e| {
                    let code = e.diagnostic_code();
                    let message = format!("invalid xml:base: {e}");
                    RdfDiagnostic::from_native_error(code, message, e)
                        .unwrap_or_else(RdfDiagnostic::from)
                })?;
        }
        if let Some(language) = attr_xml(element, XML_LANG) {
            next.language = (!language.is_empty()).then(|| language.to_string());
        }
        if let Some(direction) = attr_its(element, ITS_DIR) {
            let parsed = RdfTextDirection::from_str_token(direction)
                .ok_or_else(|| RDF_XML.parse_err(format!("invalid ITS direction {direction:?}")))?;
            // RDF 1.2 base direction is suppressed in ITS 2.0 mode (`its:version`)
            // unless the document explicitly opts into RDF 1.2 via `rdf:version="1.2"`.
            next.direction = if next.its_version && !next.rdf_version_12 {
                None
            } else {
                Some(parsed)
            };
        }
        Ok(next)
    }
}

struct RdfXmlParser {
    rows: Vec<XmlRow>,
    bnode_counter: usize,
    collection_counter: usize,
}

impl RdfXmlParser {
    /// Intern the accumulated rows into a fresh [`RdfDatasetBuilder`] and fold them
    /// through the shared [`fold_statement_layer`], then freeze. Term interning is
    /// shared across all rows, so identical terms collapse to one id (the same fold the
    /// line/Turtle-family path applies).
    fn freeze(
        self,
        mut census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
        let mut builder = RdfDatasetBuilder::new();
        let mut fold_rows: Vec<FoldRow> = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let subject = intern_term(&mut builder, &row.subject, &mut census)?;
            let predicate = builder.intern_iri(&row.predicate)?;
            let object = intern_node(&mut builder, &row.object, &mut census)?;
            fold_rows.push(FoldRow {
                subject,
                is_reifies: row.predicate == RDF_REIFIES_IRI,
                predicate,
                object,
                graph: None,
            });
        }
        fold_statement_layer(&mut builder, fold_rows)?;
        builder.freeze()
    }

    /// Returns the base scope the ROOT element left in force — the document base, after
    /// any `xml:base` the root itself carries. Child elements get their own cloned
    /// context, so a subtree's `xml:base` never reaches this answer.
    fn parse_document(
        &mut self,
        root: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<purrdf_iri::BaseScope, RdfDiagnostic> {
        let context = context.for_child(root)?;
        if is_rdf(root, "RDF") {
            for child in root.element_children() {
                self.parse_node_element(child, &context)?;
            }
        } else {
            self.parse_node_element(root, &context)?;
        }
        Ok(context.base)
    }

    fn parse_node_element(
        &mut self,
        element: Node<'_, '_>,
        parent_context: &ParseContext,
    ) -> Result<XmlNode, RdfDiagnostic> {
        let context = parent_context.for_child(element)?;
        let subject = self.subject_for_node(element, &context)?;

        if !is_rdf(element, RDF_DESCRIPTION) {
            self.insert_statement(
                subject.clone().into(),
                rdf_iri(RDF_TYPE)?,
                XmlTerm::Iri(element_iri(element, &context.base)?),
                None,
                None,
            )?;
        }
        if let Some(type_iri) = attr_rdf(element, RDF_TYPE) {
            self.insert_statement(
                subject.clone().into(),
                rdf_iri(RDF_TYPE)?,
                XmlTerm::Iri(self.iri_ref(type_iri, &context)?),
                None,
                None,
            )?;
        }

        for attr in property_attrs(element) {
            let predicate = name_iri(attr.namespace(), attr.name(), &context.base)?;
            let literal = self.context_literal(attr.value(), None, &context)?;
            self.insert_statement(
                subject.clone().into(),
                predicate,
                XmlTerm::Literal(literal),
                None,
                None,
            )?;
        }

        let mut li_counter = 0;
        for child in element.element_children() {
            self.parse_property_element(&subject, child, &context, &mut li_counter)?;
        }
        Ok(subject)
    }

    fn parse_property_element(
        &mut self,
        subject: &XmlNode,
        element: Node<'_, '_>,
        parent_context: &ParseContext,
        li_counter: &mut usize,
    ) -> Result<(), RdfDiagnostic> {
        let context = parent_context.for_child(element)?;
        let predicate = property_iri(element, &context.base, li_counter)?;
        let reifier = attr_rdf(element, RDF_ID)
            .map(|id| self.rdf_id_iri(id, &context).map(XmlNode::Iri))
            .transpose()?;
        // `rdf:annotation="IRI"` and `rdf:annotationNodeID="id"` both name the reifier
        // of the asserted triple; the former is an IRI, the latter a blank node.
        let annotation = match attr_rdf(element, RDF_ANNOTATION) {
            Some(annotation) => Some(XmlNode::Iri(self.iri_ref(annotation, &context)?)),
            None => match attr_rdf(element, RDF_ANNOTATION_NODE_ID) {
                Some(node_id) => Some(XmlNode::Blank(blank_label(node_id)?)),
                None => None,
            },
        };

        if let Some(resource) = attr_rdf(element, RDF_RESOURCE) {
            let object = XmlNode::Iri(self.iri_ref(resource, &context)?);
            self.insert_statement(
                subject.clone().into(),
                predicate,
                object.clone().into(),
                reifier,
                annotation,
            )?;
            self.insert_property_attribute_statements(&object, element, &context)?;
            return Ok(());
        }
        if let Some(node_id) = attr_rdf(element, RDF_NODE_ID) {
            let object = XmlNode::Blank(blank_label(node_id)?);
            self.insert_statement(
                subject.clone().into(),
                predicate,
                object.clone().into(),
                reifier,
                annotation,
            )?;
            self.insert_property_attribute_statements(&object, element, &context)?;
            return Ok(());
        }

        match attr_rdf(element, RDF_PARSE_TYPE) {
            Some("Resource") => {
                let object = self.fresh_bnode()?;
                self.insert_statement(
                    subject.clone().into(),
                    predicate,
                    object.clone().into(),
                    reifier,
                    annotation,
                )?;
                self.insert_property_attribute_statements(&object, element, &context)?;
                let mut li_counter = 0;
                for child in element.element_children() {
                    self.parse_property_element(&object, child, &context, &mut li_counter)?;
                }
                return Ok(());
            }
            Some("Collection") => {
                let head = self.parse_collection(element, &context)?;
                return self.insert_statement(
                    subject.clone().into(),
                    predicate,
                    head,
                    reifier,
                    annotation,
                );
            }
            Some("Literal") => {
                let xml_literal = serialize_children_as_xml(element)?;
                let literal = RdfLiteral::typed(xml_literal, rdf_iri(RDF_XML_LITERAL)?);
                return self.insert_statement(
                    subject.clone().into(),
                    predicate,
                    XmlTerm::Literal(literal),
                    reifier,
                    annotation,
                );
            }
            Some("Triple") => {
                // A triple term is an RDF 1.2 feature: without `rdf:version="1.2"` the
                // whole property is ignored (W3C `rdf12-xml-tt-01`, "Ignored triple term").
                if !context.rdf_version_12 {
                    return Ok(());
                }
                let triple = self.parse_triple_element(element, &context)?;
                return self.insert_statement(
                    subject.clone().into(),
                    predicate,
                    XmlTerm::Triple(Box::new(triple)),
                    reifier,
                    annotation,
                );
            }
            Some(other) => {
                return Err(RDF_XML.parse_err(format!("unsupported rdf:parseType {other:?}")));
            }
            None => {}
        }

        let element_children: Vec<Node<'_, '_>> = element.element_children().collect();
        if let Some(datatype) = attr_rdf(element, RDF_DATATYPE) {
            if !element_children.is_empty() {
                return Err(RDF_XML.parse_err("rdf:datatype property cannot contain node elements"));
            }
            let literal =
                RdfLiteral::typed(element_text(element), self.iri_ref(datatype, &context)?);
            return self.insert_statement(
                subject.clone().into(),
                predicate,
                XmlTerm::Literal(literal),
                reifier,
                annotation,
            );
        }

        if element_children.len() == 1 {
            let object = self.parse_node_element(element_children[0], &context)?;
            return self.insert_statement(
                subject.clone().into(),
                predicate,
                object.into(),
                reifier,
                annotation,
            );
        }
        if element_children.len() > 1 {
            return Err(RDF_XML.parse_err("property element contains more than one node element"));
        }

        if property_attrs(element).next().is_some() {
            let object = self.fresh_bnode()?;
            self.insert_statement(
                subject.clone().into(),
                predicate,
                object.clone().into(),
                reifier,
                annotation,
            )?;
            self.insert_property_attribute_statements(&object, element, &context)?;
            return Ok(());
        }

        let literal = self.context_literal(&element_text(element), None, &context)?;
        self.insert_statement(
            subject.clone().into(),
            predicate,
            XmlTerm::Literal(literal),
            reifier,
            annotation,
        )
    }

    fn insert_property_attribute_statements(
        &mut self,
        subject: &XmlNode,
        element: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<(), RdfDiagnostic> {
        for attr in property_attrs(element) {
            let literal = self.context_literal(attr.value(), None, context)?;
            self.insert_statement(
                subject.clone().into(),
                name_iri(attr.namespace(), attr.name(), &context.base)?,
                XmlTerm::Literal(literal),
                None,
                None,
            )?;
        }
        Ok(())
    }

    fn parse_collection(
        &mut self,
        element: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<XmlTerm, RdfDiagnostic> {
        let items: Vec<Node<'_, '_>> = element.element_children().collect();
        // Every cell is minted before any member is parsed, so the cells are labelled in
        // list order whatever the members nest.
        let cells = (0..items.len())
            .map(|_| self.fresh_collection_bnode())
            .collect::<Result<Vec<_>, _>>()?;
        let members = items
            .iter()
            .map(|item| self.parse_node_element(*item, context).map(XmlTerm::from))
            .collect::<Result<Vec<_>, _>>()?;
        // The three RDF vocabulary IRIs are constants: build (format + validate) each
        // once here rather than once per collection item.
        let vocab = ListVocab {
            first: XmlTerm::Iri(rdf_iri(RDF_FIRST)?),
            rest: XmlTerm::Iri(rdf_iri(RDF_REST)?),
            nil: XmlTerm::Iri(rdf_iri(RDF_NIL)?),
        };
        let rows = &mut self.rows;
        Ok(build_rdf_list(
            members,
            &vocab,
            |index| cells[index].clone().into(),
            |subject, predicate, object| {
                let XmlTerm::Iri(predicate) = predicate else {
                    unreachable!("the list vocabulary is rdf:first and rdf:rest, both IRIs")
                };
                rows.push(XmlRow {
                    subject,
                    predicate,
                    object,
                });
            },
        ))
    }

    fn parse_triple_element(
        &mut self,
        element: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<(XmlTerm, XmlTerm, XmlTerm), RdfDiagnostic> {
        let nodes: Vec<Node<'_, '_>> = element.element_children().collect();
        if nodes.len() != 1 {
            return Err(RDF_XML.parse_err("rdf:parseType=\"Triple\" requires one node element"));
        }
        let node = nodes[0];
        let triple_subject = self.subject_for_node(node, context)?;
        let node_ctx = context.for_child(node)?;

        // The single predicate/object may come from a child property element, a
        // `rdf:type` attribute, or another property attribute (literal-valued).
        let type_attr = attr_rdf(node, RDF_TYPE);
        let prop_attrs: Vec<&Attribute<'_>> = property_attrs(node).collect();
        let child_props: Vec<Node<'_, '_>> = node.element_children().collect();
        if usize::from(type_attr.is_some()) + prop_attrs.len() + child_props.len() != 1 {
            return Err(
                RDF_XML.parse_err("rdf:parseType=\"Triple\" requires exactly one predicate/object")
            );
        }
        let (predicate, object): (String, XmlTerm) = if let Some(type_iri) = type_attr {
            (
                rdf_iri(RDF_TYPE)?,
                XmlTerm::Iri(self.iri_ref(type_iri, &node_ctx)?),
            )
        } else if let Some(attr) = prop_attrs.first() {
            (
                name_iri(attr.namespace(), attr.name(), &node_ctx.base)?,
                XmlTerm::Literal(self.context_literal(attr.value(), None, &node_ctx)?),
            )
        } else {
            (
                property_iri(child_props[0], &node_ctx.base, &mut 0)?,
                self.triple_object(child_props[0], context)?,
            )
        };
        Ok((triple_subject.into(), XmlTerm::Iri(predicate), object))
    }

    fn triple_object(
        &mut self,
        property: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<XmlTerm, RdfDiagnostic> {
        let context = context.for_child(property)?;
        if let Some(resource) = attr_rdf(property, RDF_RESOURCE) {
            return Ok(XmlTerm::Iri(self.iri_ref(resource, &context)?));
        }
        if let Some(node_id) = attr_rdf(property, RDF_NODE_ID) {
            return Ok(XmlTerm::Blank(blank_label(node_id)?));
        }
        if attr_rdf(property, RDF_PARSE_TYPE) == Some("Triple") {
            return Ok(XmlTerm::Triple(Box::new(
                self.parse_triple_element(property, &context)?,
            )));
        }
        let nodes: Vec<Node<'_, '_>> = property.element_children().collect();
        if nodes.len() == 1 {
            let object = self.subject_for_node(nodes[0], &context)?;
            return Ok(object.into());
        }
        if nodes.len() > 1 {
            return Err(
                RDF_XML.parse_err("rdf:parseType=\"Triple\" object has multiple node elements")
            );
        }
        Ok(XmlTerm::Literal(self.context_literal(
            &element_text(property),
            attr_rdf(property, RDF_DATATYPE),
            &context,
        )?))
    }

    fn subject_for_node(
        &mut self,
        element: Node<'_, '_>,
        context: &ParseContext,
    ) -> Result<XmlNode, RdfDiagnostic> {
        if let Some(about) = attr_rdf(element, RDF_ABOUT) {
            return Ok(XmlNode::Iri(self.iri_ref(about, context)?));
        }
        if let Some(id) = attr_rdf(element, RDF_ID) {
            return Ok(XmlNode::Iri(self.rdf_id_iri(id, context)?));
        }
        if let Some(node_id) = attr_rdf(element, RDF_NODE_ID) {
            return Ok(XmlNode::Blank(blank_label(node_id)?));
        }
        self.fresh_bnode()
    }

    fn insert_statement(
        &mut self,
        subject: XmlTerm,
        predicate: String,
        object: XmlTerm,
        reifier: Option<XmlNode>,
        annotation: Option<XmlNode>,
    ) -> Result<(), RdfDiagnostic> {
        self.rows.push(XmlRow {
            subject: subject.clone(),
            predicate: predicate.clone(),
            object: object.clone(),
        });
        // `rdf:ID` on a property element is RDF 1.0 reification (the classic
        // rdf:Statement/subject/predicate/object quads); `rdf:annotation` /
        // `rdf:annotationNodeID` is the RDF 1.2 reifier (rdf:reifies a triple term).
        if let Some(reifier) = reifier {
            self.insert_classic_reification(
                reifier,
                subject.clone(),
                predicate.clone(),
                object.clone(),
            )?;
        }
        if let Some(annotation) = annotation {
            self.insert_reifier(annotation, subject, predicate, object);
        }
        Ok(())
    }

    /// Emit the RDF 1.0 reification quads for a property element carrying `rdf:ID`.
    fn insert_classic_reification(
        &mut self,
        reifier: XmlNode,
        subject: XmlTerm,
        predicate: String,
        object: XmlTerm,
    ) -> Result<(), RdfDiagnostic> {
        let reifier: XmlTerm = reifier.into();
        self.rows.push(XmlRow {
            subject: reifier.clone(),
            predicate: rdf_iri(RDF_TYPE)?,
            object: XmlTerm::Iri(rdf_iri(RDF_STATEMENT)?),
        });
        self.rows.push(XmlRow {
            subject: reifier.clone(),
            predicate: rdf_iri(RDF_SUBJECT)?,
            object: subject,
        });
        self.rows.push(XmlRow {
            subject: reifier.clone(),
            predicate: rdf_iri(RDF_PREDICATE)?,
            object: XmlTerm::Iri(predicate),
        });
        self.rows.push(XmlRow {
            subject: reifier,
            predicate: rdf_iri(RDF_OBJECT)?,
            object,
        });
        Ok(())
    }

    fn insert_reifier(
        &mut self,
        reifier: XmlNode,
        subject: XmlTerm,
        predicate: String,
        object: XmlTerm,
    ) {
        let quoted = XmlTerm::Triple(Box::new((subject, XmlTerm::Iri(predicate), object)));
        self.rows.push(XmlRow {
            subject: reifier.into(),
            predicate: RDF_REIFIES_IRI.to_owned(),
            object: quoted,
        });
    }

    fn context_literal(
        &self,
        lexical: &str,
        datatype: Option<&str>,
        context: &ParseContext,
    ) -> Result<RdfLiteral, RdfDiagnostic> {
        if let Some(datatype) = datatype {
            return Ok(RdfLiteral::typed(lexical, self.iri_ref(datatype, context)?));
        }
        if let Some(language) = &context.language {
            validate_language_tag(language)?;
            // A directional language-tagged literal carries the RDF 1.2 base direction;
            // the IR expands the datatype to rdf:langString on intern (C0.1).
            return Ok(RdfLiteral {
                lexical_form: lexical.to_owned(),
                datatype: None,
                language: Some(language.clone()),
                direction: context.direction,
            });
        }
        Ok(RdfLiteral::simple(lexical))
    }

    /// Resolve an `rdf:about` / `rdf:resource` reference against the base in force.
    ///
    /// RDF/XML admits relative references, so this is `BaseScope::resolve`. There is no
    /// "no base, keep the raw text" fallthrough: that is what let an unresolved relative
    /// IRI reach the frozen IR.
    fn iri_ref(&self, value: &str, context: &ParseContext) -> Result<String, RdfDiagnostic> {
        context
            .base
            .resolve(value)
            .map(|iri| iri.as_str().to_owned())
            .map_err(|e| {
                let code = e.diagnostic_code();
                let message = e.to_string();
                RdfDiagnostic::from_native_error(code, message, e)
                    .unwrap_or_else(RdfDiagnostic::from)
            })
    }

    fn rdf_id_iri(&self, value: &str, context: &ParseContext) -> Result<String, RdfDiagnostic> {
        if value.is_empty() {
            return Err(RDF_XML.parse_err("empty rdf:ID"));
        }
        // `rdf:ID="x"` denotes the same-document reference `#x`, which RFC-3986 5.2
        // resolves against the base (dropping the base's own fragment). With no base in
        // scope there is nothing to resolve against, so this hard-fails rather than
        // interning the bare `#x` as if it were an IRI.
        context
            .base
            .resolve(&format!("#{value}"))
            .map(|iri| iri.as_str().to_owned())
            .map_err(|e| {
                let code = e.diagnostic_code();
                let message = e.to_string();
                RdfDiagnostic::from_native_error(code, message, e)
                    .unwrap_or_else(RdfDiagnostic::from)
            })
    }

    fn fresh_bnode(&mut self) -> Result<XmlNode, RdfDiagnostic> {
        fresh_labelled_bnode(&mut self.bnode_counter, "rdfxml_")
    }

    fn fresh_collection_bnode(&mut self) -> Result<XmlNode, RdfDiagnostic> {
        fresh_labelled_bnode(&mut self.collection_counter, "rdfxml_list_")
    }
}

/// The next deterministic blank node of the sequence `counter` numbers under
/// `prefix`, advancing the counter.
fn fresh_labelled_bnode(counter: &mut usize, prefix: &str) -> Result<XmlNode, RdfDiagnostic> {
    let label = deterministic_blank_label_with_prefix(prefix, *counter);
    *counter += 1;
    validate_blank_label(&label)?;
    Ok(XmlNode::Blank(label))
}

/// Intern an [`XmlTerm`] subject position into the builder, returning its [`TermId`].
/// A triple term resolves its `(s, p, o)` components and interns as a triple.
fn intern_term(
    builder: &mut RdfDatasetBuilder,
    term: &XmlTerm,
    census: &mut Option<&mut crate::language_tag_forms::LanguageTagCensus>,
) -> Result<TermId, RdfDiagnostic> {
    match intern_node(builder, term, census)? {
        FoldNode::Term(id) => Ok(id),
        FoldNode::Triple { s, p, o } => Ok(builder.intern_triple(s, p, o)?),
    }
}

/// Intern an [`XmlTerm`] object into the builder, returning a [`FoldNode`]: a leaf
/// becomes `Term`, a triple term becomes `Triple` (its components already interned) so
/// the shared fold can bind it as a reifier when it is the object of an `rdf:reifies`
/// row, or re-intern it as a quoted-triple object otherwise.
fn intern_node(
    builder: &mut RdfDatasetBuilder,
    term: &XmlTerm,
    census: &mut Option<&mut crate::language_tag_forms::LanguageTagCensus>,
) -> Result<FoldNode, RdfDiagnostic> {
    match term {
        XmlTerm::Iri(iri) => Ok(FoldNode::Term(builder.intern_iri(iri)?)),
        // Text ingress: decode the `(label, scope)` encoding this codec's serializer
        // applied at egress, so a document it wrote re-parses to the very
        // `(label, scope)` pair it was written from. `rdf:nodeID` carries an XML
        // `NCName`, which is the alphabet the image test re-encodes against.
        XmlTerm::Blank(label) => Ok(FoldNode::Term(
            builder.intern_text_blank(label, LabelAlphabet::NcName)?,
        )),
        // A composite literal's embedded blank labels bind through the SAME rule
        // the `rdf:nodeID` tokens above use, so both spellings of one node agree.
        XmlTerm::Literal(literal) => {
            if let Some(census) = census.as_deref_mut() {
                census.record_literal(literal)?;
            }
            Ok(FoldNode::Term(builder.intern_literal_bound(
                literal.clone(),
                BlankBinding::Decoded(LabelAlphabet::NcName),
            )?))
        }
        XmlTerm::Triple(components) => {
            let (subject, predicate, object) = components.as_ref();
            let s = intern_term(builder, subject, census)?;
            let p = intern_term(builder, predicate, census)?;
            let o = intern_term(builder, object, census)?;
            Ok(FoldNode::Triple { s, p, o })
        }
    }
}

// ── XML tree element/attribute helpers (RDF/XML name matching) ─────────────────

fn is_rdf(element: Node<'_, '_>, local: &str) -> bool {
    element.tag_name().namespace() == Some(RDF_NS) && element.tag_name().name() == local
}

/// RDF/XML §7.4: expand only `rdf:li` property elements, counting independently
/// within each node element (including the node implied by `parseType="Resource"`).
fn property_iri(
    element: Node<'_, '_>,
    base: &purrdf_iri::BaseScope,
    li_counter: &mut usize,
) -> Result<String, RdfDiagnostic> {
    if is_rdf(element, "li") {
        // A counter cannot exceed the number of elements in the resident XML tree.
        *li_counter += 1;
        rdf_iri(&format!("_{li_counter}"))
    } else {
        element_iri(element, base)
    }
}

/// The IRI of a node element / property element: `namespace + local`.
fn element_iri(
    element: Node<'_, '_>,
    base: &purrdf_iri::BaseScope,
) -> Result<String, RdfDiagnostic> {
    name_iri(
        element.tag_name().namespace(),
        element.tag_name().name(),
        base,
    )
}

fn name_iri(
    namespace: Option<&str>,
    local: &str,
    base: &purrdf_iri::BaseScope,
) -> Result<String, RdfDiagnostic> {
    let iri = format!("{}{local}", namespace.unwrap_or_default());
    validate_iri(&iri, base)?;
    Ok(iri)
}

fn attr_rdf<'a>(element: Node<'a, '_>, local: &str) -> Option<&'a str> {
    element.attribute((RDF_NS, local))
}

fn attr_xml<'a>(element: Node<'a, '_>, local: &str) -> Option<&'a str> {
    element.attribute((XML_NS, local))
}

fn attr_its<'a>(element: Node<'a, '_>, local: &str) -> Option<&'a str> {
    element.attribute((ITS_NS, local))
}

/// Property attributes: every attribute that is NOT an `xml:`/`its:` attribute or one
/// of the reserved `rdf:` mapping attributes — exactly the purrdf-gts `property_attrs`
/// filter.
fn property_attrs<'a, 'input>(
    element: Node<'a, 'input>,
) -> impl Iterator<Item = &'a Attribute<'input>> {
    element
        .attributes()
        .iter()
        .filter(|attr| attr.namespace() != Some(XML_NS))
        .filter(|attr| attr.namespace() != Some(ITS_NS))
        .filter(|attr| {
            !(attr.namespace() == Some(RDF_NS)
                && matches!(
                    attr.name(),
                    RDF_ABOUT
                        | RDF_ID
                        | RDF_NODE_ID
                        | RDF_RESOURCE
                        | RDF_DATATYPE
                        | RDF_PARSE_TYPE
                        | RDF_TYPE
                        | RDF_VERSION
                        | RDF_ANNOTATION
                        | RDF_ANNOTATION_NODE_ID
                ))
        })
}

fn rdf_iri(local: &str) -> Result<String, RdfDiagnostic> {
    let iri = format!("{RDF_NS}{local}");
    // No document text enters this IRI: the namespace is constant and the local part
    // is a constant or generated membership ordinal, so no caller base bears on it.
    // The empty scope is literal truth rather than a discarded caller scope. The check stays
    // because a constant can be mistyped; it cannot fire on user input.
    validate_iri(&iri, &purrdf_iri::BaseScope::empty())?;
    Ok(iri)
}

/// Validate + normalize a blank-node label off `rdf:nodeID` / `rdf:annotationNodeID`.
fn blank_label(label: &str) -> Result<String, RdfDiagnostic> {
    validate_blank_label(label)?;
    Ok(label.to_owned())
}

/// Validate an IRI built from an XML qualified NAME (`namespace + local`), which is the
/// one IRI position in this codec that is not a reference and so never resolves.
///
/// A `rdf:about` / `rdf:resource` / `rdf:ID` value goes through the base scope instead
/// (see [`iri_ref`](RdfXmlParser::iri_ref)); this is only for element and attribute
/// names, whose namespace comes from an `xmlns:` declaration.
///
/// The check is the shared RFC-3987 grammar plus the absoluteness requirement, NOT the
/// bare "contains a `:`" test this used to apply. That test admitted a relative
/// reference whose first segment merely contained a colon — a `urn`-shaped namespace
/// like `xmlns:ex="urn"` composed to `urnLocal`, which has no colon and was rejected for
/// the right reason by accident, while `xmlns:ex="a:b"` composed to `a:bLocal` and was
/// accepted as "absolute" when it is a `path-noscheme` relative reference.
///
/// The scope handed in is the CALLER'S, not a locally minted empty one. It is still never
/// applied — an `xmlns:` namespace is not a reference and resolves against nothing — but
/// the refusal can now name the base in scope and say it does not apply here. The empty
/// stand-in could only say "no base IRI is in scope", which was false for anyone who had
/// passed `--base` and sent them hunting for a dropped parameter rather than at the
/// relative `xmlns:` declaration that actually caused it.
fn validate_iri(value: &str, base: &purrdf_iri::BaseScope) -> Result<(), RdfDiagnostic> {
    base.resolve_absolute_only(value)
        .map(|_| ())
        .map_err(|error| {
            RdfDiagnostic::error(
                error.diagnostic_code(),
                format!("invalid IRI from an XML qualified name: {error}"),
            )
        })
}

/// The blank-node label contract for an `rdf:nodeID` / `rdf:annotationNodeID`
/// attribute value.
///
/// Ingress is deliberately the LIBERAL union of the two alphabets a producer can
/// legitimately have written: the XML `NCName` this codec itself EMITS (the
/// RDF/XML grammar's own constraint on `rdf:nodeID`), and the Turtle/SPARQL
/// `BLANK_NODE_LABEL`, which admits the digit-led labels the text codecs carry.
/// Accepting the union means every document this workspace writes re-parses,
/// while a genuinely malformed identifier (whitespace, delimiters, control
/// characters) is still a hard parse failure.
fn validate_blank_label(label: &str) -> Result<(), RdfDiagnostic> {
    if !is_valid_label(label, LabelAlphabet::NcName)
        && !is_valid_label(label, LabelAlphabet::BlankNodeLabel)
    {
        return Err(RDF_XML.parse_err(format!("invalid blank-node identifier {label:?}")));
    }
    Ok(())
}

/// The `xml:lang` contract: the concrete syntaxes' `LANGTAG` terminal under the
/// RFC 5646 §2.1 eight-character subtag ceiling, decided by
/// [`purrdf_iri::langtag`]. That is deliberately *wider* than §2.1 — it takes
/// `en-fr-jura` and `de-419-DE`, which the `langtag` production does not — and
/// the paragraph below says why every codec in this crate must share it.
///
/// The predicate this replaced was "non-empty, hyphen-separated, every subtag
/// ASCII alphanumeric" and had NO grammar and NO length bound at all, so it
/// interned `xml:lang="1"`, `xml:lang="123-456"` and
/// `xml:lang="abcdefghijklmnop"` as language tags. Worse, it disagreed with the
/// line/Turtle codecs on the same input, so whether a document's language tag
/// survived ingestion depended on which syntax it arrived in. Both codecs now
/// ask the same module the same question.
///
/// The profile is [`langtag::Profile::ConcreteSyntaxLangtagBounded`], the one
/// acceptance language every codec in this crate names — the text parsers in
/// `text_parse` and the term projection in `projections::term` name the same
/// one. It has to be shared, because the RDF/XML serializer writes whatever
/// `@lang` a dataset carries into `xml:lang` verbatim: a dataset read from
/// `@x-purrdf-afrikaans` N-Triples, or from `@fr-be-fbcl` Turtle, must
/// round-trip through RDF/XML. Any other profile here re-opens the cross-codec
/// divergence this replacement exists to close, pointing one way or the other.
///
/// The failure reports the module's
/// [`langtag::LanguageTagError::diagnostic_code`], so the user learns which
/// production refused. RDF/XML parse diagnostics carry no line/column (the XML
/// reader does not surface one), which this does not change.
fn validate_language_tag(language: &str) -> Result<(), RdfDiagnostic> {
    check_language_tag(language, |error| {
        format!("RDF/XML: invalid language tag {language:?}: {error}")
    })
}

// ── XML-literal (`rdf:parseType="Literal"`) inclusive canonicalization ──────────

/// Serialize an element's children as the canonical XML-literal lexical form, the
/// `rdf:parseType="Literal"` object value. The literal's apex elements carry the
/// in-scope namespace declarations (inclusive canonicalization); descendants inherit
/// them and add none — matching the prior purrdf-gts XML-literal canonicalization.
fn serialize_children_as_xml(element: Node<'_, '_>) -> Result<String, RdfDiagnostic> {
    // In-scope namespace declarations on the literal apex, in declaration order
    // (excluding the implicit `xml` prefix, which is never rendered).
    let apex_ns: Vec<(String, String)> = element
        .namespaces()
        .filter(|ns| ns.name() != Some("xml"))
        .map(|ns| {
            (
                ns.name().unwrap_or_default().to_string(),
                ns.uri().to_string(),
            )
        })
        .collect();
    let mut out = String::new();
    for child in element.children() {
        if child.is_element() || child.is_text() {
            serialize_xml_node(child, Some(&apex_ns), &mut out)?;
        }
    }
    Ok(out)
}

/// One step of the XML-literal walk: an element/text node still to be written, or the end
/// tag owed to an element whose start tag is already out.
enum XmlLiteralStep<'a, 'input> {
    /// Write this node. The flag is set only for the literal's apex, which is the one
    /// element that renders the in-scope namespace declarations.
    Open(Node<'a, 'input>, bool),
    /// Close the element whose raw (prefixed) name this is.
    Close(String),
}

/// Append one node of an XML literal to `out` in canonical form.
///
/// # An explicit stack, because the content is arbitrary
///
/// The value of an `rdf:parseType="Literal"` property is OPAQUE: it is whatever XML the
/// author put there, and it lowers to a single literal STRING — no part of it reaches the IR
/// as structure, so nothing downstream bounds its depth. Walking it recursively made the
/// document's nesting the process's stack depth, which aborted on deep input. The work list
/// below makes the depth a heap cost instead, so THIS WALK adds no bound of its own.
///
/// It is not the only thing between the input and here, and the distinction matters to
/// anyone reading this for the codec's real limit. [`parse_xml`] caps element nesting as
/// the document is read, and the reader cannot tell an element that is literal content
/// from one that is structure. So a deep literal IS refused, by that cap rather than by
/// this function.
///
/// Pre-order with an owed end tag reproduces the recursive walk's bytes exactly: children are
/// pushed in reverse so they pop in document order, and the [`XmlLiteralStep::Close`] pushed
/// before them pops after the whole subtree.
fn serialize_xml_node<W: TextOut + ?Sized>(
    node: Node<'_, '_>,
    apex_ns: Option<&[(String, String)]>,
    out: &mut W,
) -> Result<(), RdfDiagnostic> {
    let mut stack = vec![XmlLiteralStep::Open(node, true)];
    while let Some(step) = stack.pop() {
        let (node, is_apex) = match step {
            XmlLiteralStep::Close(raw) => {
                out.push_str("</");
                out.push_str(&raw);
                out.push('>');
                continue;
            }
            XmlLiteralStep::Open(node, is_apex) => (node, is_apex),
        };
        if node.is_text() {
            if let Some(text) = node.text() {
                RDF_XML.push_xml(text, Context::Text, out)?;
            }
            continue;
        }
        if !node.is_element() {
            continue;
        }
        let raw = raw_name(node);
        out.push('<');
        out.push_str(&raw);
        if let Some(namespaces) = apex_ns.filter(|_| is_apex) {
            for (prefix, iri) in namespaces {
                if prefix.is_empty() {
                    push_xml_attribute("xmlns", iri, out)?;
                } else {
                    out.push_str(" xmlns:");
                    out.push_str(prefix);
                    out.push_str("=\"");
                    RDF_XML.push_xml(iri, Context::Attribute, out)?;
                    out.push('"');
                }
            }
        }
        for attr in node.attributes() {
            out.push(' ');
            out.push_str(&raw_attr_name(node, attr));
            out.push_str("=\"");
            RDF_XML.push_xml(attr.value(), Context::Attribute, out)?;
            out.push('"');
        }
        // Canonical XML has no self-closing form: always emit a start/end pair.
        out.push('>');
        stack.push(XmlLiteralStep::Close(raw));
        stack.extend(
            node.children()
                .rev()
                .filter(|child| child.is_element() || child.is_text())
                .map(|child| XmlLiteralStep::Open(child, false)),
        );
    }
    Ok(())
}

/// The raw (prefixed) element name as it would be written: `prefix:local` when the
/// element's namespace has a bound prefix, else its local name.
fn raw_name(node: Node<'_, '_>) -> String {
    let name = node.tag_name();
    qualify(node, name.namespace(), name.name())
}

/// The raw (prefixed) attribute name. An unprefixed attribute carries no namespace.
fn raw_attr_name(node: Node<'_, '_>, attr: &Attribute<'_>) -> String {
    match attr.namespace() {
        Some(ns) => qualify(node, Some(ns), attr.name()),
        None => attr.name().to_string(),
    }
}

fn qualify(node: Node<'_, '_>, namespace: Option<&str>, local: &str) -> String {
    match namespace {
        Some(ns) => match node.lookup_prefix(ns) {
            Some(prefix) if !prefix.is_empty() => format!("{prefix}:{local}"),
            _ => local.to_string(),
        },
        None => local.to_string(),
    }
}

/// Append ` name="value"` with the value escaped on its way into the sink.
///
/// The interpolating spelling — `write!(out, " name=\"{}\"", escape(value)?)` — is what
/// forced the allocation: a format argument has to exist as a value before it can be
/// interpolated. Naming the shape instead lets the escaped bytes go straight through.
fn push_xml_attribute<W: TextOut + ?Sized>(
    name: &str,
    value: &str,
    out: &mut W,
) -> Result<(), RdfDiagnostic> {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    RDF_XML.push_xml(value, Context::Attribute, out)?;
    out.push('"');
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────────
// Serialize: SerGraph → RDF/XML text
// ───────────────────────────────────────────────────────────────────────────────

/// One property to render under a subject: a base `(predicate, object)` pair, or an RDF
/// 1.2 reifier binding `<rid> rdf:reifies <<( s p o )>>` rendered with a
/// `parseType="Triple"` object.
enum PropertyItem {
    /// A base quad property: `(predicate-id, object-id)`.
    Pair(usize, usize),
    /// An `rdf:reifies` binding to the quoted triple `(s, p, o)` term-ids.
    Reifies(usize, usize, usize),
}

/// Serialize a default-graph [`SerGraph`] to RDF/XML text, grouping by subject.
///
/// Lowers the graph exactly as the prior `to_rdf_quads` path did: the base quads, then
/// each NON-internal reifier binding as a `<rid> rdf:reifies <<( s p o )>>` triple (a
/// `parseType="Triple"` object), then each annotation as a plain triple. When the caller
/// drops the statement layer (star-incapable RDF/XML egress), `graph.reifiers` carries
/// only self-reifier sentinels (skipped) and `graph.annotations` is empty, so only the
/// base quads render. Named graphs are rejected (RDF/XML is a single-graph syntax).
///
/// # The base
///
/// RDF/XML's row in the format registry sets `emits_base`, so a base reaching this graph
/// is declared as `xml:base` on the `rdf:RDF` root and every `rdf:about` / `rdf:resource`
/// reference is spelled against it. Those are precisely the two attributes the parser
/// resolves through the base scope, so the document reads back to the same terms. Element
/// and attribute NAMES are built from namespace IRIs, which are not references and never
/// resolve against a base, so they stay absolute — as does the `rdf:nodeID` label, which
/// is not an IRI at all.
///
/// Subject GROUPING keys ([`subject_key`]) stay on the absolute IRI, so the emitted
/// element order is the same whether or not a base is in force.
fn write_rdfxml<W: TextOut + ?Sized>(graph: &SerGraph, out: &mut W) -> Result<(), RdfDiagnostic> {
    let named = graph.quads.iter().any(|(_, _, _, g)| g.is_some())
        || graph.reifiers.iter().any(|(_, _, g)| g.is_some())
        || graph.annotations.iter().any(|(_, _, _, g)| g.is_some());
    if named {
        return Err(RDF_XML.serialize_err("cannot serialize a named graph"));
    }

    // One map keyed by the rendered subject, holding BOTH the first term id seen for
    // that key and its property list — where two maps cost a second tree walk and a
    // clone of every key. The `or_insert_with` keeps the first-writer-wins term id, and
    // the `BTreeMap` key order (which decides element order) is untouched.
    let mut subjects: BTreeMap<String, (usize, Vec<PropertyItem>)> = BTreeMap::new();
    for &(s, p, o, _) in &graph.quads {
        let key = subject_key(graph, s)?;
        subjects
            .entry(key)
            .or_insert_with(|| (s, Vec::new()))
            .1
            .push(PropertyItem::Pair(p, o));
    }
    for &(rid, (s, p, o), _) in &graph.reifiers {
        // A triple TERM keys its own components under its own id (a self-reference, the
        // inline quoted-triple binding) — its components render inline wherever it
        // appears, so it carries no `rdf:reifies` row, exactly as `to_rdf_quads` skips it.
        if graph
            .terms
            .get(rid)
            .is_some_and(|t| t.kind == SerTermKind::Triple && t.reifier == Some(rid))
        {
            continue;
        }
        let key = subject_key(graph, rid)?;
        subjects
            .entry(key)
            .or_insert_with(|| (rid, Vec::new()))
            .1
            .push(PropertyItem::Reifies(s, p, o));
    }
    for &(r, p, v, _) in &graph.annotations {
        let key = subject_key(graph, r)?;
        subjects
            .entry(key)
            .or_insert_with(|| (r, Vec::new()))
            .1
            .push(PropertyItem::Pair(p, v));
    }

    // One reifier index for the whole document: every quoted-triple object below
    // resolves through it in O(1) rather than scanning the reifier table. Built before
    // the namespace pre-pass because that pass descends through quoted triples too — a
    // predicate nested inside a `parseType="Triple"` element needs its prefix declared on
    // the root just as much as a top-level one does.
    let reifier_index = graph.reifier_index();
    let namespaces = serializer_namespaces(graph, &subjects, &reifier_index)?;
    out.push_str(
        "<?xml version=\"1.0\"?>\n<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:xsd=\"http://www.w3.org/2001/XMLSchema#\"",
    );
    for (namespace, prefix) in &namespaces {
        if prefix != "rdf" && prefix != "xsd" {
            out.push_str(" xmlns:");
            out.push_str(prefix);
            out.push_str("=\"");
            RDF_XML.push_xml(namespace, Context::Attribute, out)?;
            out.push('"');
        }
    }
    // The document base, when one is in force: `xml:base` on the root scopes it to the
    // whole document, which is what every relativized `rdf:about` / `rdf:resource` below
    // resolves against on re-read.
    if let Some(base) = graph.base() {
        push_xml_attribute("xml:base", base.as_str(), out)?;
    }
    // Declare RDF 1.2 so a round-trip preserves triple terms and base direction (their
    // parse is gated on `rdf:version="1.2"`).
    out.push_str(" rdf:version=\"1.2\">\n");

    for (subject, properties) in subjects.into_values() {
        out.push_str("  <rdf:Description");
        write_node_attribute(out, graph, subject)?;
        out.push_str(">\n");
        for property in properties {
            match property {
                PropertyItem::Pair(predicate, object) => {
                    write_property(
                        out,
                        "    ",
                        graph,
                        &reifier_index,
                        predicate,
                        object,
                        &namespaces,
                    )?;
                }
                PropertyItem::Reifies(s, p, o) => {
                    write_reifies(out, "    ", graph, &reifier_index, (s, p, o), &namespaces)?;
                }
            }
        }
        out.push_str("  </rdf:Description>\n");
    }

    out.push_str("</rdf:RDF>\n");
    Ok(())
}

/// Render an `rdf:reifies` binding to the quoted triple `(s, p, o)` as a
/// `parseType="Triple"` property, matching the prior path's
/// `<rid> rdf:reifies <<( s p o )>>` rendering.
fn write_reifies<W: TextOut + ?Sized>(
    out: &mut W,
    indent: &str,
    graph: &SerGraph,
    reifier_index: &ReifierIndex,
    (s, p, o): (usize, usize, usize),
    namespaces: &BTreeMap<String, String>,
) -> Result<(), RdfDiagnostic> {
    let name = serializer_qname(RDF_REIFIES_IRI, namespaces)?;
    let _ = writeln!(out, "{indent}<{name} rdf:parseType=\"Triple\">");
    write_triple_node(
        out,
        &format!("{indent}  "),
        graph,
        reifier_index,
        (s, p, o),
        namespaces,
    )?;
    let _ = writeln!(out, "{indent}</{name}>");
    Ok(())
}

/// The grouping key for a subject term: `I<iri>` for an IRI, `B<label>` for a blank node.
fn subject_key(graph: &SerGraph, tid: usize) -> Result<String, RdfDiagnostic> {
    let term = RDF_XML.term(graph, tid)?;
    match term.kind {
        SerTermKind::Iri => Ok(format!("I{}", RDF_XML.value(term)?)),
        SerTermKind::Bnode => Ok(format!("B{}", RDF_XML.value(term)?)),
        other => Err(RDF_XML.serialize_err(format!(
            "a subject must be an IRI or blank node, got {other:?}"
        ))),
    }
}

/// Write the `rdf:about` / `rdf:nodeID` attribute for a subject node term.
///
/// `rdf:about` is an IRI REFERENCE, so it is spelled against the document base declared
/// as `xml:base` on the root; `rdf:nodeID` is a blank-node label and is not.
fn write_node_attribute<W: TextOut + ?Sized>(
    out: &mut W,
    graph: &SerGraph,
    tid: usize,
) -> Result<(), RdfDiagnostic> {
    let term = RDF_XML.term(graph, tid)?;
    match term.kind {
        SerTermKind::Iri => {
            push_xml_attribute(
                "rdf:about",
                &iri_reference(graph, RDF_XML.value(term)?),
                out,
            )?;
        }
        SerTermKind::Bnode => {
            push_xml_attribute("rdf:nodeID", RDF_XML.value(term)?, out)?;
        }
        other => {
            return Err(RDF_XML.serialize_err(format!(
                "a subject must be an IRI or blank node, got {other:?}"
            )));
        }
    }
    Ok(())
}

/// Bind a prefix to every namespace this document's element names will use.
///
/// A namespace declaration is written on the `rdf:RDF` root, BEFORE any body, so every
/// predicate the body can reach has to be known here. That includes the predicates nested
/// inside a `parseType="Triple"` element, which the walk below descends into: they used to
/// be left to "qualify lazily in `write_property`", where the missing entry silently
/// became the bare prefix `ns`. No generated prefix is ever spelled `ns` — they are `ns0`,
/// `ns1`, … — so those elements went out bound to an UNDECLARED prefix and the emitted
/// document was not namespace-well-formed.
///
/// Top-level predicates are registered first and in their existing order, so their prefix
/// numbers are exactly what they were; a nested predicate's namespace only ever adds a
/// binding the document was missing.
///
/// # Termination
///
/// The descent into quoted triples carries a `visited` set over object term ids, so it
/// terminates on any `SerGraph` — including one whose term table is self-reaching, which
/// `write_property` itself relies on its producer to rule out.
fn serializer_namespaces(
    graph: &SerGraph,
    subjects: &BTreeMap<String, (usize, Vec<PropertyItem>)>,
    reifier_index: &ReifierIndex,
) -> Result<BTreeMap<String, String>, RdfDiagnostic> {
    let mut namespaces = BTreeMap::from([
        (RDF_NS.to_string(), "rdf".to_string()),
        (XSD_NS.to_string(), "xsd".to_string()),
    ]);
    let mut next = 0usize;
    // Quoted triples still to walk, in discovery order, and the object term ids already
    // enqueued — a FIFO over a `Vec` so the traversal (and therefore the prefix
    // numbering) is deterministic.
    let mut pending: Vec<(usize, usize, usize)> = Vec::new();
    let mut visited: BTreeSet<usize> = BTreeSet::new();
    for (_, properties) in subjects.values() {
        for property in properties {
            match *property {
                PropertyItem::Pair(predicate, object) => {
                    let iri = RDF_XML.value(RDF_XML.term(graph, predicate)?)?;
                    register_namespace(iri, &mut namespaces, &mut next)?;
                    enqueue_quoted_triple(
                        graph,
                        reifier_index,
                        object,
                        &mut pending,
                        &mut visited,
                    )?;
                }
                PropertyItem::Reifies(s, p, o) => {
                    register_namespace(RDF_REIFIES_IRI, &mut namespaces, &mut next)?;
                    // Not deduplicated: a `Reifies` row is a top-level property, so the
                    // list is already bounded by the input, and its `(s, p, o)` is not a
                    // term id the `visited` set keys on. Deduplication happens one level
                    // down, where a quoted-triple TERM is what repeats.
                    pending.push((s, p, o));
                }
            }
        }
    }
    let mut cursor = 0;
    while let Some(&(_, predicate, object)) = pending.get(cursor) {
        cursor += 1;
        let iri = RDF_XML.value(RDF_XML.term(graph, predicate)?)?;
        register_namespace(iri, &mut namespaces, &mut next)?;
        enqueue_quoted_triple(graph, reifier_index, object, &mut pending, &mut visited)?;
    }
    Ok(namespaces)
}

/// Bind the next `nsN` prefix to `iri`'s namespace, unless it already has one.
///
/// The namespace is [`split_property_iri`]'s, so a predicate RDF/XML cannot name is
/// refused HERE — before a single byte is written — rather than at the element that
/// would have carried it.
fn register_namespace(
    iri: &str,
    namespaces: &mut BTreeMap<String, String>,
    next: &mut usize,
) -> Result<(), RdfDiagnostic> {
    let (namespace, _) = split_property_iri(iri)?;
    if !namespaces.contains_key(namespace) {
        namespaces.insert(namespace.to_string(), format!("ns{next}"));
        *next += 1;
    }
    Ok(())
}

/// Queue the `(s, p, o)` a quoted-triple object stands for, if `object` is one.
///
/// This is the same resolution [`write_property`]'s `SerTermKind::Triple` arm performs,
/// so the pre-pass reaches exactly the predicates the body will write. A triple term with
/// no reifier binding is left alone rather than diagnosed here: `write_property` raises
/// that failure with the message it has always raised, and this function's job is
/// namespaces.
fn enqueue_quoted_triple(
    graph: &SerGraph,
    reifier_index: &ReifierIndex,
    object: usize,
    pending: &mut Vec<(usize, usize, usize)>,
    visited: &mut BTreeSet<usize>,
) -> Result<(), RdfDiagnostic> {
    let term = RDF_XML.term(graph, object)?;
    if term.kind != SerTermKind::Triple {
        return Ok(());
    }
    let Some(spo) = term.reifier.and_then(|rf| reifier_index.get(rf)) else {
        return Ok(());
    };
    if visited.insert(object) {
        pending.push(spo);
    }
    Ok(())
}

/// Write one `<predicate>object</predicate>` property, resolving a quoted-triple object
/// through `rdf:parseType="Triple"`.
///
/// A quoted-triple object nests one `rdf:Description` holding one property, so a
/// nested triple term is written by a loop: each level writes its opening lines and
/// holds back its two closing lines, and once the innermost property is written the
/// held closings are written innermost first.
///
/// # Termination
///
/// The explicit stack contains borrowed predicate names, never rendered closing
/// lines. Producers guarantee an acyclic term table (the GTS boundary checks it).
/// Indentation stops growing at 64 spaces, so both traversal memory and output
/// size are linear in nesting depth. Shallow documents retain their exact bytes.
fn write_property<W: TextOut + ?Sized>(
    out: &mut W,
    indent: &str,
    graph: &SerGraph,
    reifier_index: &ReifierIndex,
    mut predicate: usize,
    mut object: usize,
    namespaces: &BTreeMap<String, String>,
) -> Result<(), RdfDiagnostic> {
    let mut closings = Vec::new();
    loop {
        let name = serializer_qname(RDF_XML.value(RDF_XML.term(graph, predicate)?)?, namespaces)?;
        let term = RDF_XML.term(graph, object)?;
        property_indent(out, indent.len(), closings.len(), 0);
        let _ = write!(out, "<{name}");
        match term.kind {
            SerTermKind::Iri => {
                push_xml_attribute(
                    "rdf:resource",
                    &iri_reference(graph, RDF_XML.value(term)?),
                    out,
                )?;
                out.push_str("/>\n");
            }
            SerTermKind::Bnode => {
                push_xml_attribute("rdf:nodeID", RDF_XML.value(term)?, out)?;
                out.push_str("/>\n");
            }
            SerTermKind::Literal => {
                if let Some(language) = &term.lang {
                    push_xml_attribute("xml:lang", language, out)?;
                }
                if let Some(direction) = &term.direction {
                    let _ = write!(out, " xmlns:its=\"{ITS_NS}\" its:dir=\"{direction}\"");
                }
                if let Some(datatype) = term.datatype {
                    push_xml_attribute(
                        "rdf:datatype",
                        RDF_XML.value(RDF_XML.term(graph, datatype)?)?,
                        out,
                    )?;
                }
                out.push('>');
                RDF_XML.push_xml(RDF_XML.value(term)?, Context::Text, out)?;
                let _ = writeln!(out, "</{name}>");
            }
            SerTermKind::Triple => {
                let (subject, nested_predicate, nested_object) = term
                    .reifier
                    .and_then(|rf| reifier_index.get(rf))
                    .ok_or_else(|| RDF_XML.serialize_err("a triple term has no reifier binding"))?;
                out.push_str(" rdf:parseType=\"Triple\">\n");
                property_indent(out, indent.len(), closings.len(), 2);
                out.push_str("<rdf:Description");
                write_node_attribute(out, graph, subject)?;
                out.push_str(">\n");
                closings.push(name);
                predicate = nested_predicate;
                object = nested_object;
                continue;
            }
        }
        break;
    }
    for (depth, name) in closings.into_iter().enumerate().rev() {
        property_indent(out, indent.len(), depth, 2);
        out.push_str("</rdf:Description>\n");
        property_indent(out, indent.len(), depth, 0);
        let _ = writeln!(out, "</{name}>");
    }
    Ok(())
}

/// Pretty-printing must not turn a linear term chain into quadratic output.
fn property_indent<W: TextOut + ?Sized>(out: &mut W, base: usize, depth: usize, extra: usize) {
    const SPACES: &str = "                                                                ";
    let count = base
        .saturating_add(depth.saturating_mul(4))
        .saturating_add(extra);
    out.push_str(&SPACES[..count.min(SPACES.len())]);
}

fn write_triple_node<W: TextOut + ?Sized>(
    out: &mut W,
    indent: &str,
    graph: &SerGraph,
    reifier_index: &ReifierIndex,
    (s, p, o): (usize, usize, usize),
    namespaces: &BTreeMap<String, String>,
) -> Result<(), RdfDiagnostic> {
    let _ = write!(out, "{indent}<rdf:Description");
    write_node_attribute(out, graph, s)?;
    out.push_str(">\n");
    write_property(
        out,
        &format!("{indent}  "),
        graph,
        reifier_index,
        p,
        o,
        namespaces,
    )?;
    let _ = writeln!(out, "{indent}</rdf:Description>");
    Ok(())
}

/// Spell an IRI that will be written into an attribute the RDF/XML grammar treats as a
/// REFERENCE (`rdf:about`, `rdf:resource`), relative to the document base when one is in
/// force.
///
/// Delegates to [`ser_model::spell_iri`], which is the one relativization seam in this
/// crate; this codec performs no reference arithmetic of its own.
fn iri_reference<'a>(graph: &SerGraph, iri: &'a str) -> Cow<'a, str> {
    super::ser_model::spell_iri(iri, graph.base())
}

/// Render `iri` as the `prefix:local` element name RDF/XML spells a predicate with.
///
/// The prefix comes from `namespaces`, which [`serializer_namespaces`] has already
/// populated for EVERY predicate this document will write — including the ones nested
/// inside a `parseType="Triple"` element. A missing entry is therefore a bug in that
/// pre-pass, not a case to paper over: the previous code substituted a bare `ns` here,
/// and since no generated prefix is ever spelled `ns` (they are `ns0`, `ns1`, …), the
/// element went out bound to an UNDECLARED prefix and the document was not
/// namespace-well-formed at all. It fails closed instead.
fn serializer_qname<'a>(
    iri: &'a str,
    namespaces: &'a BTreeMap<String, String>,
) -> Result<SerializerQName<'a>, RdfDiagnostic> {
    let (namespace, local) = split_property_iri(iri)?;
    let prefix = namespaces.get(namespace).ok_or_else(|| {
        RDF_XML.serialize_err(format!(
            "no prefix is declared for namespace `{namespace}` (predicate `{iri}`); an \
             RDF/XML element name may not use an undeclared prefix"
        ))
    })?;
    Ok(SerializerQName { prefix, local })
}

/// A borrowed element name: the explicit traversal stack allocates no strings.
struct SerializerQName<'a> {
    prefix: &'a str,
    local: &'a str,
}

impl std::fmt::Display for SerializerQName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.prefix, self.local)
    }
}

/// Split a predicate IRI into the `(namespace, local)` halves of an RDF/XML element name,
/// at the LONGEST split for which `local` is a lawful `NCName`.
///
/// # What the local part has to satisfy
///
/// An element name is a `QName`, and
///
/// > `QName ::= PrefixedName | UnprefixedName`
/// >
/// > `PrefixedName ::= Prefix ':' LocalPart`
/// >
/// > `LocalPart ::= NCName`
/// >
/// > `NCName ::= NCNameStartChar NCNameChar*`
/// >
/// > `NCNameChar ::= NameChar - ':'`
/// >
/// > `NCNameStartChar ::= NameStartChar - ':'`
///
/// — Namespaces in XML 1.0 (Third Edition) §3 / §4, over
///
/// > `NameStartChar ::= ':' | [A-Z] | '_' | [a-z] | [#xC0-#xD6] | [#xD8-#xF6] |`
/// > `[#xF8-#x2FF] | [#x370-#x37D] | [#x37F-#x1FFF] | [#x200C-#x200D] |`
/// > `[#x2070-#x218F] | [#x2C00-#x2FEF] | [#x3001-#xD7FF] | [#xF900-#xFDCF] |`
/// > `[#xFDF0-#xFFFD] | [#x10000-#xEFFFF]`
/// >
/// > `NameChar ::= NameStartChar | '-' | '.' | [0-9] | #xB7 | [#x300-#x36F] |`
/// > `[#x203F-#x2040]`
///
/// — XML 1.0 Fifth Edition §2.3 `[4]` / `[4a]`, transcribed once in
/// [`purrdf_iri::terminals`] and reached here rather than retyped. The `':'` both XML
/// classes admit is subtracted in BOTH positions, because a prefixed element name holds
/// exactly one colon and it is the separator.
///
/// # Why the split is searched rather than guessed
///
/// The former rule split at the last `'#'`, `'/'` or `':'` and, when the tail that fell
/// out was not a name, gave up and returned `(iri, "property")`. That fallback is not a
/// degradation, it is a REWRITE: the whole IRI became the namespace, `property` became
/// the local part, and the reader on the other side concatenated them back into
/// `<iri>property` — a predicate the author never wrote, emitted with exit zero. Every
/// NFD-decomposed local name took that path, because U+0301 is a `NameChar` that no
/// Unicode property the old class asked about carries.
///
/// A delimiter is not what the grammar cares about; the character classes are. So this
/// walks backwards from the end over `NCNameChar`, remembering the LEFTMOST position that
/// is also an `NCNameStartChar`, and splits there. Nothing is assumed about where a
/// namespace "should" end:
///
/// * `…/ns#foo` splits at the `'#'` anyway — `'#'` is no `NameChar`, so the walk stops
///   there of its own accord and the familiar answer falls out of the general rule.
/// * `…/ns#1abc` splits inside the tail, giving namespace `…/ns#1` and local `abc`.
///   Concatenation is still the identity, so the predicate reads back unchanged where it
///   used to come back as `…/ns#1abcproperty`.
/// * `…/ns#a:b` splits after the colon, for the same reason: `':'` is not an
///   `NCNameChar`.
///
/// # When there is no split at all
///
/// RDF/XML offers no second spelling for a predicate — no `rdf:resource`-style escape
/// hatch, no way to write an element name that is not a `QName` — so an IRI with no
/// `NCName` suffix (`http://example.org/123`, or anything ending in a delimiter) simply
/// cannot be serialized in this syntax. That is refused, naming the IRI. An empty
/// namespace is refused for the same reason: a prefix may not be bound to the empty
/// string, and no absolute IRI can reach that case anyway, since its scheme separator is
/// a `':'` the walk cannot cross.
fn split_property_iri(iri: &str) -> Result<(&str, &str), RdfDiagnostic> {
    let mut start = None;
    for (index, ch) in iri.char_indices().rev() {
        if !terminals::is_ncname_char(ch) {
            break;
        }
        if terminals::is_ncname_start(ch) {
            start = Some(index);
        }
    }
    let split = start.filter(|&index| index > 0).ok_or_else(|| {
        RDF_XML.serialize_err(format!(
            "predicate `{iri}` has no XML NCName suffix, so RDF/XML cannot name it: an \
             element name is a QName whose local part must match `NCName ::= \
             NCNameStartChar NCNameChar*`, and this syntax has no other way to spell a \
             predicate"
        ))
    })?;
    Ok(iri.split_at(split))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_codecs::ser_model::SerTerm;

    fn object_chain(depth: usize) -> SerGraph {
        let term = |kind, value, reifier| SerTerm {
            kind,
            value,
            reifier,
            datatype: None,
            lang: None,
            direction: None,
        };
        let mut graph = SerGraph::default();
        graph.terms.push(term(
            SerTermKind::Iri,
            Some("http://example.org/s".into()),
            None,
        ));
        graph.terms.push(term(
            SerTermKind::Iri,
            Some("http://example.org/p".into()),
            None,
        ));
        let mut object = 0;
        for _ in 0..depth {
            let id = graph.terms.len();
            graph.terms.push(term(SerTermKind::Triple, None, Some(id)));
            graph.reifiers.push((id, (0, 1, object), None));
            object = id;
        }
        graph
    }

    #[test]
    fn nested_property_preserves_shallow_bytes() {
        let graph = object_chain(1);
        let namespaces = BTreeMap::from([("http://example.org/".into(), "ex".into())]);
        let mut out = String::new();
        write_property(
            &mut out,
            "    ",
            &graph,
            &graph.reifier_index(),
            1,
            2,
            &namespaces,
        )
        .unwrap();
        assert_eq!(
            out,
            concat!(
                "    <ex:p rdf:parseType=\"Triple\">\n",
                "      <rdf:Description rdf:about=\"http://example.org/s\">\n",
                "        <ex:p rdf:resource=\"http://example.org/s\"/>\n",
                "      </rdf:Description>\n",
                "    </ex:p>\n",
            )
        );
    }

    #[test]
    fn deep_property_has_linear_output_on_small_stack() {
        // Count and discard output: a regression must fail its byte budget,
        // never allocate the quadratic document it is intended to detect.
        struct Counter {
            bytes: usize,
            lines: usize,
        }
        impl std::fmt::Write for Counter {
            fn write_str(&mut self, value: &str) -> std::fmt::Result {
                self.bytes += value.len();
                self.lines += value.bytes().filter(|&b| b == b'\n').count();
                assert!(
                    self.bytes <= 40_000_000,
                    "nested XML exceeded its linear byte budget"
                );
                Ok(())
            }
        }
        impl TextOut for Counter {
            fn push_str(&mut self, value: &str) {
                std::fmt::Write::write_str(self, value).unwrap();
            }
            fn push(&mut self, value: char) {
                std::fmt::Write::write_char(self, value).unwrap();
            }
        }
        purrdf_stack::on_stack(128 * 1024, || {
            let depth = 100_000;
            let graph = object_chain(depth);
            let namespaces = BTreeMap::from([("http://example.org/".into(), "ex".into())]);
            let mut out = Counter { bytes: 0, lines: 0 };
            write_property(
                &mut out,
                "    ",
                &graph,
                &graph.reifier_index(),
                1,
                graph.terms.len() - 1,
                &namespaces,
            )
            .unwrap();
            assert_eq!(out.lines, 4 * depth + 1);
        })
        .expect("spawn");
    }

    /// The in-scope base a caller-supplied base string produces, matching what the
    /// public `parse_dataset` entry point builds.
    fn scope(base: Option<&str>) -> purrdf_iri::BaseScope {
        super::super::parse::base_scope_for(base).expect("fixture base is absolute")
    }

    /// Parse RDF/XML straight into a frozen dataset, for assertions over quads.
    fn parse(text: &str, base: Option<&str>) -> Arc<RdfDataset> {
        parse_rdfxml_document(text, &mut scope(base), None).expect("parse rdf/xml")
    }

    /// An `xml:lang` document with `lang` on the literal-bearing property.
    fn lang_document(lang: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>\n<rdf:RDF \
             xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
             xmlns:ex=\"http://example.org/\">\
             <rdf:Description rdf:about=\"http://example.org/s\">\
             <ex:p xml:lang=\"{lang}\">v</ex:p>\
             </rdf:Description></rdf:RDF>"
        )
    }

    /// A REFUSAL IS A CLAIM TOO.
    ///
    /// The predicate this codec used to apply had no grammar and no length
    /// bound, so `xml:lang="1"`, `"9-9"`, `"123-456"` and `"abcdefghijklmnop"`
    /// were all interned as language tags — and the line/Turtle codecs refused
    /// the same strings, so a document's language tag survived or did not
    /// depending only on which syntax carried it.
    ///
    /// Both halves are asserted, because tightening is exactly where
    /// over-refusal hides: the refused column is what the old predicate wrongly
    /// took, and the accepted column is the neighbouring tag at the same site,
    /// which must still parse. A change that only proved the refusal would be
    /// the mirror bug — and this codec is on the round-trip path for every
    /// dataset the text codecs read, so an over-refusal here makes a document
    /// that parses un-serializable.
    #[test]
    fn xml_lang_refuses_non_tags_and_still_takes_their_valid_neighbours() {
        // (refused, the neighbour one edit away that must still be taken)
        let pairs: &[(&str, &str)] = &[
            // No grammar at all: a bare digit run is not a `LANGTAG` primary
            // subtag, which must be one or more ASCII letters.
            ("1", "en"),
            ("9-9", "en-US"),
            ("123-456", "zh-Hans-CN"),
            ("-", "en"),
            ("en-", "en"),
            // No length bound at all: the §2.1 ceiling applies outside private
            // use, and `abcdefgh` one character inside it proves that is what
            // refused the neighbour above.
            ("abcdefghijklmnop", "abcdefgh"),
            ("en-abcdefghijklmnop", "en-abcdefgh"),
            // …and it stops AT the private-use marker, not before it.
            ("en-abcdefghi-x-a", "en-abcdefgh-x-a"),
            // Every subtag after the first is `alphanum`, at any length.
            ("x-purrdf-afri!", "x-purrdf-afrikaans"),
        ];
        for (refused, accepted) in pairs {
            let error = parse_rdfxml_document(&lang_document(refused), &mut scope(None), None)
                .expect_err(&format!("xml:lang={refused:?} must be refused"));
            assert!(
                error.message.contains("invalid language tag"),
                "{refused:?}: {}",
                error.message
            );
            assert!(
                error.code.starts_with("langtag-"),
                "{refused:?} must carry the langtag module's code, got {:?}",
                error.code
            );
            assert!(
                parse_rdfxml_document(&lang_document(accepted), &mut scope(None), None).is_ok(),
                "xml:lang={accepted:?} must still be accepted"
            );
        }

        // Everything the text codecs accept must round-trip through RDF/XML,
        // which is why this site names the same profile they do. A tag missing
        // from this list is a dataset that parses and cannot be serialized.
        for accepted in [
            // Well-formed RFC 5646.
            "en",
            "en-US",
            "zh-Hans-CN",
            "de-CH-x-phonebk",
            "i-enochian",
            // Private use past the §2.1 cap: this workspace's own artifacts and
            // a downstream project's published family.
            "x-purrdf-english",
            "x-purrdf-afrikaans",
            "x-purrdf-norwegiannynorsk",
            "x-gmeow-norwegiannynorsk",
            // Terminal-only tags. The first two are carried by approved W3C
            // ShEx validation vectors and reach this codec whenever such a
            // dataset is serialized to RDF/XML.
            "en-fr-jura",
            "fr-be-fbcl",
            "e",
            "en-US-abc",
            "de-419-DE",
            "en-x",
        ] {
            assert!(
                parse_rdfxml_document(&lang_document(accepted), &mut scope(None), None).is_ok(),
                "xml:lang={accepted:?} must be accepted"
            );
        }
    }

    /// A DEEP DOCUMENT IS A DIAGNOSTIC, NOT A DEAD PROCESS.
    ///
    /// Twenty thousand nested `rdf:Description` elements once aborted the `purrdf` binary
    /// with `SIGABRT`, past what `catch_unwind` can see. The XML reader's depth cap is what
    /// refuses them now, and this is the end-to-end proof that it does.
    ///
    /// An `rdf:parseType="Literal"` whose CONTENT is deeply nested is the second shape: its
    /// canonicalization walked the subtree recursively, so it overflowed on XML the RDF
    /// grammar never descends into. That walk is iterative now, and the same cap bounds the
    /// reader underneath it.
    #[test]
    fn a_deeply_nested_document_is_refused_rather_than_overflowing_the_stack() {
        const DEPTH: usize = 20_000;
        const HEAD: &str = "<?xml version=\"1.0\"?>\n<rdf:RDF \
            xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
            xmlns:ex=\"http://example.org/\">";

        let striped = format!(
            "{HEAD}<rdf:Description rdf:about=\"http://example.org/s\">{}{}</rdf:Description></rdf:RDF>",
            "<ex:p><rdf:Description>".repeat(DEPTH),
            "</rdf:Description></ex:p>".repeat(DEPTH),
        );
        let xml_literal = format!(
            "{HEAD}<rdf:Description rdf:about=\"http://example.org/s\">\
             <ex:p rdf:parseType=\"Literal\">{}x{}</ex:p></rdf:Description></rdf:RDF>",
            "<a>".repeat(DEPTH),
            "</a>".repeat(DEPTH),
        );

        for (name, text) in [("node striping", &striped), ("XML literal", &xml_literal)] {
            let error = parse_rdfxml_document(text, &mut scope(None), None)
                .err()
                .unwrap_or_else(|| panic!("{name}: a 20 000-deep document must be refused"));
            assert!(
                error.message.contains("element nesting reaches"),
                "{name}: the refusal must name the nesting, got: {}",
                error.message
            );
        }
    }

    /// RDF/XML's customary internal entities (`&xsd;`, `&ex;`) expand inside attribute
    /// values, so the datatype and subject IRIs are the full ones; a document that asks for
    /// an external entity is refused rather than fetched.
    #[test]
    fn internal_entities_expand_in_rdfxml_and_external_ones_are_refused() {
        let text = r#"<?xml version="1.0"?>
<!DOCTYPE rdf:RDF [
  <!ENTITY xsd "http://www.w3.org/2001/XMLSchema#">
  <!ENTITY ex "http://example.org/">
]>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://example.org/">
  <rdf:Description rdf:about="&ex;s">
    <ex:p rdf:datatype="&xsd;integer">7</ex:p>
  </rdf:Description>
</rdf:RDF>"#;
        let dataset = parse(text, None);
        let nquads = crate::native_codecs::serialize_dataset_with(
            &dataset,
            crate::NativeRdfFormat::NQuads,
            None,
            &crate::native_codecs::SerializeOptions {
                selection: crate::SerializeGraph::Dataset,
                statement_layer: crate::native_codecs::StatementLayer::Project,
                jsonld_options: None,
            },
        )
        .map(|outcome| String::from_utf8(outcome.bytes).expect("utf8"))
        .expect("serialize n-quads");
        assert_eq!(
            nquads,
            "<http://example.org/s> <http://example.org/p> \"7\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n"
        );

        let external = text.replace(
            r#"<!ENTITY ex "http://example.org/">"#,
            r#"<!ENTITY ex SYSTEM "http://example.org/ex.ent">"#,
        );
        assert!(parse_rdfxml_document(&external, &mut scope(None), None).is_err());

        // An external subset is never fetched, so its default attributes and entity
        // declarations could be missing: refused, with the reason. The internal-only
        // document above is the valid neighbour.
        let subset = text.replacen(
            "<!DOCTYPE rdf:RDF [",
            "<!DOCTYPE rdf:RDF SYSTEM \"x.dtd\" [",
            1,
        );
        let error = parse_rdfxml_document(&subset, &mut scope(None), None)
            .expect_err("an external subset is refused");
        assert!(
            format!("{error:?}").contains("external DTD subset"),
            "{error:?}"
        );
        let bare = "<!DOCTYPE rdf:RDF SYSTEM \"x.dtd\"><rdf:RDF \
            xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/>";
        assert!(parse_rdfxml_document(bare, &mut scope(None), None).is_err());
    }

    /// …AND ORDINARY RDF/XML IS UNTOUCHED. Node/property striping spends TWO elements per
    /// RDF nesting level, so a document nested far past anything an author writes still has
    /// to parse — a bound that cost real documents would be worse than the crash.
    #[test]
    fn ordinary_element_nesting_is_untouched_by_the_bound() {
        const DEPTH: usize = 30;
        let text = format!(
            "<?xml version=\"1.0\"?>\n<rdf:RDF \
             xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
             xmlns:ex=\"http://example.org/\">\
             <rdf:Description rdf:about=\"http://example.org/s\">{}\
             <ex:leaf>x</ex:leaf>{}</rdf:Description></rdf:RDF>",
            "<ex:p><rdf:Description>".repeat(DEPTH),
            "</rdf:Description></ex:p>".repeat(DEPTH),
        );
        let dataset = parse(&text, None);
        assert_eq!(
            dataset.quads().count(),
            DEPTH + 1,
            "one triple per nesting level, plus the leaf"
        );
    }

    /// Serialize a frozen dataset to RDF/XML with the RDF 1.2 statement layer PROJECTED
    /// away (declared loss for RDF/XML under the transcode contract), matching the
    /// production arm `serialize_dataset_to_format` takes for this format.
    fn serialize(dataset: &RdfDataset) -> String {
        crate::native_codecs::serialize_dataset_with(
            dataset,
            crate::NativeRdfFormat::RdfXml,
            None,
            &crate::native_codecs::SerializeOptions {
                selection: crate::SerializeGraph::Dataset,
                statement_layer: crate::native_codecs::StatementLayer::Project,
                jsonld_options: None,
            },
        )
        .map(|outcome| String::from_utf8(outcome.bytes).expect("utf8"))
        .expect("serialize rdf/xml")
    }

    #[test]
    fn description_with_property_round_trips() {
        let text = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:eg="http://example.org/">
  <rdf:Description rdf:about="http://example.org/s">
    <eg:p rdf:resource="http://example.org/o"/>
  </rdf:Description>
</rdf:RDF>"#;
        let ds = parse(text, None);
        assert_eq!(ds.quad_count(), 1);
        // Serialize → re-parse must be isomorphic.
        let xml = serialize(&ds);
        let reparsed = parse(&xml, None);
        assert!(
            crate::datasets_isomorphic(
                &ds,
                &reparsed,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap(),
            "rdf/xml round-trip must be isomorphic"
        );
    }

    #[test]
    fn typed_node_emits_rdf_type() {
        let text = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:eg="http://example.org/">
  <eg:Thing rdf:about="http://example.org/s"/>
</rdf:RDF>"#;
        let ds = parse(text, None);
        assert_eq!(ds.quad_count(), 1, "typed node element emits rdf:type quad");
    }

    #[test]
    fn literal_with_lang_and_datatype() {
        let text = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:eg="http://example.org/">
  <rdf:Description rdf:about="http://example.org/s">
    <eg:label xml:lang="en">hello</eg:label>
    <eg:count rdf:datatype="http://www.w3.org/2001/XMLSchema#integer">42</eg:count>
  </rdf:Description>
</rdf:RDF>"#;
        let ds = parse(text, None);
        assert_eq!(ds.quad_count(), 2);
    }

    #[test]
    fn collection_expands_to_list() {
        let text = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:eg="http://example.org/">
  <rdf:Description rdf:about="http://example.org/s">
    <eg:items rdf:parseType="Collection">
      <rdf:Description rdf:about="http://example.org/a"/>
      <rdf:Description rdf:about="http://example.org/b"/>
    </eg:items>
  </rdf:Description>
</rdf:RDF>"#;
        let ds = parse(text, None);
        // head quad + 2*(first,rest) = 1 + 4.
        assert_eq!(ds.quad_count(), 5, "two-item collection expands to a list");
    }

    #[test]
    fn rdf_id_resolves_against_base() {
        let text = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:eg="http://example.org/">
  <rdf:Description rdf:ID="x">
    <eg:p rdf:resource="http://example.org/o"/>
  </rdf:Description>
</rdf:RDF>"#;
        let ds = parse(text, Some("http://base.example/doc"));
        assert!(
            ds.term_id_by_value(&crate::TermValue::Iri(
                "http://base.example/doc#x".to_owned()
            ))
            .is_some(),
            "rdf:ID resolves to base#x"
        );
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The property writer against its recursive reference, and at a hundred thousand
    //! levels on a 128 KiB thread.

    use std::collections::BTreeMap;

    use super::super::ser_model::term_walk_tests::lower;
    use super::super::ser_model::{ReifierIndex, SerGraph, SerTermKind};
    use super::{
        Context, ITS_NS, RDF_NS, RDF_XML, RdfDiagnostic, iri_reference, push_xml_attribute,
        serializer_qname, write_node_attribute, write_property,
    };
    use core::fmt::Write as _;
    use purrdf_core::TermValue;

    /// The recursive reference of [`write_property`], with its triple-node helper.
    fn reference_property(
        out: &mut String,
        indent: &str,
        graph: &SerGraph,
        ix: &ReifierIndex,
        predicate: usize,
        object: usize,
        namespaces: &BTreeMap<String, String>,
    ) -> Result<(), RdfDiagnostic> {
        let name = serializer_qname(RDF_XML.value(RDF_XML.term(graph, predicate)?)?, namespaces)?;
        let term = RDF_XML.term(graph, object)?;
        match term.kind {
            SerTermKind::Iri => {
                let _ = write!(out, "{indent}<{name}");
                push_xml_attribute(
                    "rdf:resource",
                    &iri_reference(graph, RDF_XML.value(term)?),
                    out,
                )?;
                out.push_str("/>\n");
            }
            SerTermKind::Bnode => {
                let _ = write!(out, "{indent}<{name}");
                push_xml_attribute("rdf:nodeID", RDF_XML.value(term)?, out)?;
                out.push_str("/>\n");
            }
            SerTermKind::Literal => {
                let _ = write!(out, "{indent}<{name}");
                if let Some(language) = &term.lang {
                    push_xml_attribute("xml:lang", language, out)?;
                }
                if let Some(direction) = &term.direction {
                    let _ = write!(out, " xmlns:its=\"{ITS_NS}\" its:dir=\"{direction}\"");
                }
                if let Some(datatype) = term.datatype {
                    push_xml_attribute(
                        "rdf:datatype",
                        RDF_XML.value(RDF_XML.term(graph, datatype)?)?,
                        out,
                    )?;
                }
                out.push('>');
                RDF_XML.push_xml(RDF_XML.value(term)?, Context::Text, out)?;
                let _ = writeln!(out, "</{name}>");
            }
            SerTermKind::Triple => {
                let (s, p, o) = term
                    .reifier
                    .and_then(|rf| ix.get(rf))
                    .ok_or_else(|| RDF_XML.serialize_err("a triple term has no reifier binding"))?;
                let _ = writeln!(out, "{indent}<{name} rdf:parseType=\"Triple\">");
                let inner = format!("{indent}  ");
                let _ = write!(out, "{inner}<rdf:Description");
                write_node_attribute(out, graph, s)?;
                out.push_str(">\n");
                reference_property(out, &format!("{inner}  "), graph, ix, p, o, namespaces)?;
                let _ = writeln!(out, "{inner}</rdf:Description>");
                let _ = writeln!(out, "{indent}</{name}>");
            }
        }
        Ok(())
    }

    fn namespaces() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("http://example.org/".to_owned(), "ex".to_owned()),
            (RDF_NS.to_owned(), "rdf".to_owned()),
        ])
    }

    /// The looped writer writes every generated object exactly as the recursive
    /// reference does — including, when a nested subject is not a node, the text written
    /// before the refusal and the refusal itself.
    #[test]
    fn the_property_writer_agrees_with_its_recursive_reference_on_generated_objects() {
        let (mut nested, mut refused) = (0, 0);
        for seed in 0..400_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = purrdf_core::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                purrdf_core::term_fixture::TermShape::IriPredicates,
            );
            nested += usize::from(budget < 7);
            let mut graph = SerGraph::default();
            let object = lower(&mut graph, &value);
            let predicate = lower(&mut graph, &TermValue::iri("http://example.org/p0"));
            let ix = graph.reifier_index();
            let (mut written, mut expected) = (String::new(), String::new());
            let result = write_property(
                &mut written,
                "  ",
                &graph,
                &ix,
                predicate,
                object,
                &namespaces(),
            );
            let reference = reference_property(
                &mut expected,
                "  ",
                &graph,
                &ix,
                predicate,
                object,
                &namespaces(),
            );
            assert_eq!(
                format!("{result:?}"),
                format!("{reference:?}"),
                "seed {seed}"
            );
            refused += usize::from(result.is_err());
            if result.is_ok() {
                assert_eq!(written, expected, "seed {seed}: {value:?}");
            } else {
                assert!(expected.starts_with(&written), "seed {seed}: {value:?}");
            }
        }
        assert!(
            nested > 0,
            "some generated object nests a triple term in one"
        );
        assert!(
            refused > 0,
            "some generated object has a subject that is not a node"
        );
    }

    /// A triple-term object three thousand levels deep is written on a thread whose whole
    /// stack is 128 KiB, every level one `parseType="Triple"` element holding one
    /// description. RDF/XML indents each level one step deeper, so the document grows with
    /// the square of the depth; three thousand levels is far past what a recursive writer's
    /// frames fit in that stack while keeping the document a few tens of megabytes.
    #[test]
    fn a_three_thousand_level_object_is_written_on_a_128_kib_thread() {
        const LEVELS: usize = 3_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let value = purrdf_core::term_fixture::triple_chain(LEVELS);
            let mut graph = SerGraph::default();
            let object = lower(&mut graph, &value);
            drop(value);
            let predicate = lower(&mut graph, &TermValue::iri("http://example.org/q"));
            let ix = graph.reifier_index();
            let mut written = String::new();
            write_property(
                &mut written,
                "",
                &graph,
                &ix,
                predicate,
                object,
                &namespaces(),
            )
            .expect("every nested subject is an IRI");
            assert_eq!(
                written.matches("rdf:parseType=\"Triple\"").count(),
                LEVELS,
                "one triple element a level"
            );
            assert!(written.ends_with("</ex:q>\n"));
        })
        .expect("the thread starts");
    }
}
