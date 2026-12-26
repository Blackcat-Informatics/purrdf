// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::RdfLocation;
use crate::ir::term::{RDF_DIR_LANG_STRING, RDF_LANG_STRING, XSD_STRING};

mod literal_error;
mod traits;
pub use literal_error::LiteralComponentError;

/// RDF term category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RdfTermKind {
    /// An IRI.
    Iri,
    /// A blank node.
    BlankNode,
    /// A literal.
    Literal,
    /// An RDF 1.2 triple term (quoted triple).
    Triple,
}

/// RDF 1.2 base direction for directional language-tagged literals.
///
/// The one direction type of the RDF stack, defined in `purrdf-cdt` (the lowest
/// crate every direction-carrying crate reaches) and named here under the IR's
/// spelling: `as_str` writes the `ltr`/`rtl` token and `from_str_token` reads it.
pub use purrdf_cdt::TextDirection as RdfTextDirection;

/// An RDF literal, including RDF 1.2 language direction when available.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RdfLiteral {
    /// The lexical form, byte-for-byte as authored.
    pub lexical_form: String,
    /// The datatype IRI; `None` means the implied default (`rdf:dirLangString`
    /// for a directional language tag, `rdf:langString` for a language tag
    /// without direction, otherwise `xsd:string`), expanded at intern time.
    pub datatype: Option<String>,
    /// The language tag, for language-tagged strings.
    pub language: Option<String>,
    /// The RDF 1.2 base direction, for directional language-tagged strings.
    pub direction: Option<RdfTextDirection>,
}

impl thin_rust_error::StructuredError for RdfLiteral {
    thin_rust_error::error_visit! {
        @record self { lexical_form, datatype, language, direction } => "rdf-literal" {
            "lexical" => Text(&self.lexical_form),
            "datatype" => Value(self.datatype.as_deref().map_or(
                thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Identifier)),
            "language" => Value(self.language.as_deref().map_or(
                thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Text)),
            "direction" => Value(self.direction.map_or(
                thin_rust_error::ErrorValue::Absent,
                |direction| thin_rust_error::ErrorValue::Code(direction.as_str()))),
        }
    }
}

/// The stable diagnostic code for a literal whose datatype, language and
/// direction do not agree. Language-tag *grammar* failures do not use it: they
/// carry `purrdf_iri::langtag`'s own `langtag-*` code, because that module owns
/// the grammar and its refusal reasons.
pub(crate) const LITERAL_SHAPE_CODE: &str = "rdf-ir-literal-shape";

impl RdfLiteral {
    /// Validate the relationship between an expanded datatype, language and
    /// direction, and the well-formedness of the language tag itself.
    ///
    /// Call after applying any ingress-specific implied datatype rules. A
    /// language tag is judged by the one owner of the grammar,
    /// [`purrdf_iri::langtag`], under
    /// [`Profile::ConcreteSyntaxLangtagBounded`](purrdf_iri::langtag::Profile::ConcreteSyntaxLangtagBounded)
    /// — the same acceptance language every codec reader names, so a tag this
    /// kernel admits is exactly a tag the concrete syntaxes can write and read
    /// back. This still does NOT check datatype lexical validity.
    ///
    /// The judgement is case-insensitive (the `LANGTAG` terminal is
    /// `[a-zA-Z]+('-'[a-zA-Z0-9]+)*`), so it gives the same answer either side of
    /// the intern-time lowercase fold: `en-US` and `en-us` are both accepted.
    ///
    /// # Errors
    /// Refuses missing language tags, datatype/direction mismatches, and any
    /// language tag the grammar does not accept — including the empty tag.
    pub fn validate_components(
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> Result<(), LiteralComponentError> {
        match Self::diagnose_components_with_memory(
            datatype,
            language,
            direction,
            &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
        ) {
            Ok(()) => Ok(()),
            Err(purrdf_lex::control::ControlledError::Native(cause)) => Err(cause),
            Err(purrdf_lex::control::ControlledError::Control(_)) => {
                // This borrowed grammar scan allocates nothing, and Resident
                // disables the only possible control source: progress callbacks.
                unreachable!("resident language diagnosis has no callback")
            }
        }
    }

    pub(crate) fn diagnose_components_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<
        (),
        purrdf_lex::control::ControlledError<
            LiteralComponentError,
            purrdf_lex::allocation::StorageError,
        >,
    > {
        if let Some(language) = language {
            // The grammar first: a datatype/direction mismatch on a tag that is
            // not a language tag at all would report the downstream symptom.
            if let Err(error) = purrdf_iri::langtag::parse_with_memory(
                language,
                purrdf_iri::langtag::Profile::ConcreteSyntaxLangtagBounded,
                memory,
            ) {
                let error = match error {
                    purrdf_lex::control::ControlledError::Control(cause) => {
                        return Err(purrdf_lex::control::ControlledError::Control(cause));
                    }
                    purrdf_lex::control::ControlledError::Native(cause) => cause,
                };
                return Err(LiteralComponentError::LanguageTag(error).into());
            }
            if datatype != Self::language_datatype_iri(direction) {
                return Err(LiteralComponentError::DatatypeMismatch.into());
            }
        } else {
            if direction.is_some() {
                return Err(LiteralComponentError::DirectionWithoutLanguage.into());
            }
            if matches!(datatype, RDF_LANG_STRING | RDF_DIR_LANG_STRING) {
                return Err(LiteralComponentError::LanguageDatatypeWithoutLanguage.into());
            }
        }
        Ok(())
    }

    /// The RDF datatype implied by a language tag and its optional base direction:
    /// [`purrdf_iri::vocab::language_datatype_iri`] over the direction's presence.
    #[must_use]
    pub const fn language_datatype_iri(direction: Option<RdfTextDirection>) -> &'static str {
        purrdf_iri::vocab::language_datatype_iri(direction.is_some())
    }

    /// The expanded datatype used when this owned literal is interned.
    ///
    /// A language tag determines the datatype, regardless of an explicit
    /// datatype field: `rdf:dirLangString` with a base direction, otherwise
    /// `rdf:langString`. Without a language tag, an explicit datatype is
    /// preserved and an absent datatype expands to `xsd:string`.
    /// This borrows the existing IRI or a constant and does not allocate.
    #[must_use]
    pub fn datatype_iri(&self) -> &str {
        Self::datatype_iri_from_parts(
            self.datatype.as_deref(),
            self.language.as_deref(),
            self.direction,
        )
    }

    /// The same expanded datatype over a borrowed native literal's fields.
    #[must_use]
    pub fn datatype_iri_from_parts<'a>(
        datatype: Option<&'a str>,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> &'a str {
        match (language, direction, datatype) {
            (Some(_), direction, _) => Self::language_datatype_iri(direction),
            (None, _, Some(datatype)) => datatype,
            (None, _, None) => XSD_STRING,
        }
    }

    /// A simple literal: bare lexical form with no datatype, language, or
    /// direction.
    pub fn simple(lexical_form: impl Into<String>) -> Self {
        Self {
            lexical_form: lexical_form.into(),
            datatype: None,
            language: None,
            direction: None,
        }
    }

    /// A datatyped literal from its lexical form and datatype IRI.
    pub fn typed(lexical_form: impl Into<String>, datatype: impl Into<String>) -> Self {
        Self {
            lexical_form: lexical_form.into(),
            datatype: Some(datatype.into()),
            language: None,
            direction: None,
        }
    }

    /// A language-tagged string from its lexical form and language tag, with
    /// no base direction.
    pub fn language_tagged(lexical_form: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            lexical_form: lexical_form.into(),
            datatype: None,
            language: Some(language.into()),
            direction: None,
        }
    }
}

/// Owned RDF 1.2 term.
///
/// Deliberately exhaustive (NOT `#[non_exhaustive]`): the RDF data model fixes the
/// set of term kinds (IRI, blank node, literal, triple term), so consumers SHOULD
/// match all four — there is no future variant to guard against.
/// Its value traits and its drop walk deep quoted triples on heap work lists
/// rather than recursing through them; the published representation, and moving
/// values out of its variants, are unchanged.
#[derive(Debug, PartialEq, Eq, Hash)]
pub enum RdfTerm {
    /// An IRI, by its full string.
    Iri(String),
    /// A blank node, by its label (without the `_:` prefix).
    BlankNode(String),
    /// A literal.
    Literal(RdfLiteral),
    /// An RDF 1.2 triple term (quoted triple).
    Triple(Box<RdfTriple>),
}

purrdf_lex::constructors! {
    impl RdfTerm {
        /// An IRI term from its full string.
        #[must_use]
        pub fn iri(value) -> Self::Iri;
        /// A blank-node term from its label (without the `_:` prefix).
        #[must_use]
        pub fn blank_node(value) -> Self::BlankNode;
    }
}

impl thin_rust_error::StructuredError for RdfTerm {
    thin_rust_error::error_visit! {
        Iri(iri)=>"rdf-model-iri"{"iri"=>Identifier(iri)},
        BlankNode(label)=>"rdf-model-blank"{"label"=>Text(label)},
        Literal(literal)=>"rdf-model-literal"{"literal"=>Record(literal)},
        Triple(triple)=>"rdf-model-triple"{"triple"=>Record(triple.as_ref())},
    }
}

impl thin_rust_error::StructuredError for RdfTriple {
    thin_rust_error::error_visit! {
        @record self {subject,predicate,object,location}=>"rdf-model-statement"{
            "subject"=>Record(&self.subject),"predicate"=>Identifier(&self.predicate),
            "object"=>Record(&self.object),
            "location"=>Value(self.location.as_ref().map_or(thin_rust_error::ErrorValue::Absent,|location|thin_rust_error::ErrorValue::Record(location))),
        }
    }
}

impl RdfTerm {
    /// A literal term.
    #[must_use]
    pub fn literal(literal: RdfLiteral) -> Self {
        Self::Literal(literal)
    }

    /// An RDF 1.2 triple term (quoted triple) from an owned triple.
    #[must_use]
    pub fn triple(triple: RdfTriple) -> Self {
        Self::Triple(Box::new(triple))
    }

    /// This term's category.
    #[must_use]
    pub fn kind(&self) -> RdfTermKind {
        match self {
            Self::Iri(_) => RdfTermKind::Iri,
            Self::BlankNode(_) => RdfTermKind::BlankNode,
            Self::Literal(_) => RdfTermKind::Literal,
            Self::Triple(_) => RdfTermKind::Triple,
        }
    }

    /// Fold this term bottom-up over [`try_fold_nested`](crate::try_fold_nested)'s work
    /// list: `leaf` answers for every term that is not a triple term, `predicate` for a
    /// triple term's predicate IRI, and `triple` combines a triple term's subject,
    /// predicate and object answers — each folded fully, in that order — into its own.
    /// The first error ends the fold and is returned.
    ///
    /// # Errors
    ///
    /// The first error `leaf`, `predicate` or `triple` returns.
    pub fn try_fold<T, E>(
        &self,
        mut leaf: impl FnMut(&Self) -> Result<T, E>,
        mut predicate: impl FnMut(&str) -> Result<T, E>,
        mut triple: impl FnMut(T, T, T) -> Result<T, E>,
    ) -> Result<T, E> {
        /// One node of a term's nesting: a term, or a triple term's predicate IRI.
        #[derive(Clone, Copy)]
        enum Node<'t> {
            Term(&'t RdfTerm),
            Predicate(&'t str),
        }
        crate::try_fold_nested(
            Node::Term(self),
            &mut (),
            |(), node| match node {
                Node::Term(Self::Triple(t)) => Ok(crate::Nested::Triple(
                    Node::Term(&t.subject),
                    Node::Predicate(&t.predicate),
                    Node::Term(&t.object),
                )),
                Node::Term(term) => leaf(term).map(crate::Nested::Leaf),
                Node::Predicate(iri) => predicate(iri).map(crate::Nested::Leaf),
            },
            |(), _, s, p, o| triple(s, p, o),
        )
    }
}

/// Renders the term in its canonical form (`<iri>`, `_:label`, a typed/lang literal,
/// or the RDF 1.2 triple-term shorthand `<< … >>`) — the single source of truth is
/// [`crate::turtle::display_term`] (the same rendering [`crate::turtle::emit_term`]
/// produces for an in-alphabet term), so `Display` and the serializer never
/// diverge on emittable terms. `Display` is a diagnostic surface, not document
/// egress: a blank-node label outside the Turtle alphabet still renders here
/// verbatim so a message can name the caller's own label, while `emit_term`
/// escapes it into the target alphabet.
impl core::fmt::Display for RdfTerm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&crate::turtle::display_term(self))
    }
}

/// Owned RDF 1.2 triple. The model keeps triple-term subjects representable;
/// downstream adapters decide whether a target store can encode them.
///
/// Dropping a triple never recurses once per quoted-triple level, so a term
/// nested as deep as memory allows drops on any stack. That makes `RdfTriple`
/// a `Drop` type: construct it with a struct literal or [`RdfTriple::new`],
/// read and assign its fields in place, and take an owned triple apart with
/// [`RdfTriple::into_parts`] rather than by moving its fields out.
pub struct RdfTriple {
    /// The subject term (may itself be a triple term).
    pub subject: RdfTerm,
    /// The predicate IRI.
    pub predicate: String,
    /// The object term.
    pub object: RdfTerm,
    /// The source location the triple was parsed from, when known.
    pub location: Option<RdfLocation>,
}

impl RdfTriple {
    /// A triple from its subject, predicate IRI, and object, with no location.
    pub fn new(subject: RdfTerm, predicate: impl Into<String>, object: RdfTerm) -> Self {
        Self {
            subject,
            predicate: predicate.into(),
            object,
            location: None,
        }
    }

    /// Attaches a source location; an empty location is dropped rather than
    /// stored.
    #[must_use]
    pub fn with_location(mut self, location: RdfLocation) -> Self {
        if !location.is_empty() {
            self.location = Some(location);
        }
        self
    }

    /// The triple's subject, predicate, object and location, by value: what
    /// destructuring the struct by value gave before it became a `Drop` type.
    /// Nothing is copied or allocated.
    #[must_use]
    pub fn into_parts(mut self) -> (RdfTerm, String, RdfTerm, Option<RdfLocation>) {
        (
            core::mem::replace(&mut self.subject, traits::PLACEHOLDER),
            core::mem::take(&mut self.predicate),
            core::mem::replace(&mut self.object, traits::PLACEHOLDER),
            self.location.take(),
        )
    }
}

/// Owned RDF 1.2 quad with optional adapter/source context.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RdfQuad {
    /// The subject term (may itself be a triple term).
    pub subject: RdfTerm,
    /// The predicate IRI.
    pub predicate: String,
    /// The object term.
    pub object: RdfTerm,
    /// The named graph the quad belongs to (`None` = default graph).
    pub graph_name: Option<RdfTerm>,
    /// The source location the quad was parsed from, when known.
    pub location: Option<RdfLocation>,
}

impl RdfQuad {
    /// A default-graph quad from its subject, predicate IRI, and object, with
    /// no location.
    pub fn new(subject: RdfTerm, predicate: impl Into<String>, object: RdfTerm) -> Self {
        Self {
            subject,
            predicate: predicate.into(),
            object,
            graph_name: None,
            location: None,
        }
    }

    /// Places the quad in a named graph.
    #[must_use]
    pub fn in_graph(mut self, graph_name: RdfTerm) -> Self {
        self.graph_name = Some(graph_name);
        self
    }

    /// Attaches a source location; an empty location is dropped rather than
    /// stored.
    #[must_use]
    pub fn with_location(mut self, location: RdfLocation) -> Self {
        if !location.is_empty() {
            self.location = Some(location);
        }
        self
    }
}

/// RDF 1.2 reifier binding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RdfReifier {
    /// The reifier term (the RDF 1.2 `~` handle naming a triple occurrence).
    pub reifier: RdfTerm,
    /// The reified statement (the triple the reifier binds).
    pub statement: RdfTriple,
    /// The named graph the reifier declaration was asserted in (`None` = default
    /// graph). A reifier declared inside a TriG/N-Quads `GRAPH g { … }` block carries
    /// that graph so `GRAPH ?g { << … >> … }` binds `?g` to it.
    pub graph: Option<RdfTerm>,
    /// The source location the reifier binding was parsed from, when known.
    pub location: Option<RdfLocation>,
}

impl RdfReifier {
    /// A reifier binding in the default graph, with no location.
    pub fn new(reifier: RdfTerm, statement: RdfTriple) -> Self {
        Self {
            reifier,
            statement,
            graph: None,
            location: None,
        }
    }

    /// A reifier binding asserted in a specific named graph (`None` = default graph).
    #[must_use]
    pub fn in_graph(mut self, graph: Option<RdfTerm>) -> Self {
        self.graph = graph;
        self
    }

    /// Attaches a source location; an empty location is dropped rather than
    /// stored.
    #[must_use]
    pub fn with_location(mut self, location: RdfLocation) -> Self {
        if !location.is_empty() {
            self.location = Some(location);
        }
        self
    }
}

/// RDF 1.2 statement annotation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RdfAnnotation {
    /// The reifier term the annotation is asserted about.
    pub reifier: RdfTerm,
    /// The annotation's predicate IRI.
    pub predicate: String,
    /// The annotation's object term.
    pub object: RdfTerm,
    /// The named graph the annotation was asserted in (`None` = default graph); see
    /// [`RdfReifier::graph`].
    pub graph: Option<RdfTerm>,
    /// The source location the annotation was parsed from, when known.
    pub location: Option<RdfLocation>,
}

impl RdfAnnotation {
    /// An annotation on a reifier in the default graph, with no location.
    pub fn new(reifier: RdfTerm, predicate: impl Into<String>, object: RdfTerm) -> Self {
        Self {
            reifier,
            predicate: predicate.into(),
            object,
            graph: None,
            location: None,
        }
    }

    /// An annotation asserted in a specific named graph (`None` = default graph).
    #[must_use]
    pub fn in_graph(mut self, graph: Option<RdfTerm>) -> Self {
        self.graph = graph;
        self
    }

    /// Attaches a source location; an empty location is dropped rather than
    /// stored.
    #[must_use]
    pub fn with_location(mut self, location: RdfLocation) -> Self {
        if !location.is_empty() {
            self.location = Some(location);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tag a concrete syntax could legally write must still be admitted —
    /// the refusal below is only worth having if its neighbours survive.
    #[test]
    fn well_formed_language_tags_are_still_admitted() {
        for tag in [
            "en",
            "en-US",
            "en-us",
            "zh-Hans-CN",
            "zh-hans-cn",
            "de-CH-x-phonebk",
            "i-enochian",
            "x-purrdf-afrikaans",
            "x-gmeow-english",
            "en-fr-jura",
            "fr-be-fbcl",
        ] {
            RdfLiteral::validate_components(RDF_LANG_STRING, Some(tag), None).unwrap_or_else(
                |reason| panic!("{tag:?} is well-formed but was refused: {reason}"),
            );
            // The intern-time lowercase fold must not change the answer: the
            // `LANGTAG` terminal is case-insensitive, so the check is the same
            // either side of it.
            let folded = purrdf_iri::langtag::identity_fold(tag);
            RdfLiteral::validate_components(RDF_LANG_STRING, Some(folded.as_str()), None)
                .unwrap_or_else(|reason| panic!("{folded:?} refused after the fold: {reason}"));
        }
    }

    /// The hole this check closes: a tag no parser could read must never reach a
    /// serializer, and the refusal must name the grammar rule that refused it.
    #[test]
    fn malformed_language_tags_are_refused_with_the_grammars_own_code() {
        for tag in ["1", "9-9", "123-456", "en-", "-", "en us", "!!!", ""] {
            let cause = RdfLiteral::validate_components(RDF_LANG_STRING, Some(tag), None)
                .expect_err("a malformed language tag must not construct");
            let code = cause.diagnostic_code();
            let message = cause.message();
            assert!(
                code.starts_with("langtag-"),
                "{tag:?} reported {code:?}, not a grammar code"
            );
            assert!(!message.is_empty(), "{tag:?} reported an empty reason");
            let original = purrdf_iri::langtag::parse_with(
                tag,
                purrdf_iri::langtag::Profile::ConcreteSyntaxLangtagBounded,
            )
            .expect_err("same grammar");
            assert_eq!(cause, LiteralComponentError::LanguageTag(original));
            assert_eq!(
                std::error::Error::source(&cause)
                    .unwrap()
                    .downcast_ref::<purrdf_iri::langtag::LanguageTagError>(),
                Some(&original)
            );
            // Grammar still precedes a simultaneous datatype disagreement.
            assert_eq!(
                RdfLiteral::validate_components(XSD_STRING, Some(tag), None),
                Err(cause)
            );
        }
    }

    /// A datatype/language/direction disagreement is NOT a grammar failure and
    /// keeps its own code, so the two stay distinguishable downstream.
    #[test]
    fn shape_failures_keep_the_literal_shape_code() {
        for (datatype, language, direction, expected) in [
            (
                RDF_LANG_STRING,
                Some("en"),
                Some(RdfTextDirection::Ltr),
                LiteralComponentError::DatatypeMismatch,
            ),
            (
                XSD_STRING,
                None,
                Some(RdfTextDirection::Rtl),
                LiteralComponentError::DirectionWithoutLanguage,
            ),
            (
                RDF_LANG_STRING,
                None,
                None,
                LiteralComponentError::LanguageDatatypeWithoutLanguage,
            ),
            (
                RDF_DIR_LANG_STRING,
                None,
                None,
                LiteralComponentError::LanguageDatatypeWithoutLanguage,
            ),
        ] {
            let cause = RdfLiteral::validate_components(datatype, language, direction)
                .expect_err("mismatched components must not construct");
            assert_eq!(cause.diagnostic_code(), LITERAL_SHAPE_CODE);
            assert_eq!(cause, expected);
        }
    }

    #[test]
    fn display_for_rdfterm_matches_canonical_emit() {
        assert_eq!(
            RdfTerm::iri("https://example.org/s").to_string(),
            "<https://example.org/s>"
        );
        assert_eq!(RdfTerm::blank_node("b0").to_string(), "_:b0");
        // `Display` MUST delegate to the single-source-of-truth serializer for ALL
        // four RDF term kinds (IRI, blank node, literal, triple term).
        for t in [
            RdfTerm::iri("https://example.org/x"),
            RdfTerm::blank_node("b1"),
            RdfTerm::literal(RdfLiteral::simple("hello")),
            RdfTerm::triple(RdfTriple::new(
                RdfTerm::iri("https://example.org/s"),
                "https://example.org/p",
                RdfTerm::iri("https://example.org/o"),
            )),
        ] {
            assert_eq!(t.to_string(), crate::turtle::emit_term(&t));
        }
    }
}
