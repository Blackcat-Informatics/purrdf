// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-markdown` — a Markdown document becomes an RDF 1.2 graph along
//! its own structure.
//!
//! The whole law this crate applies is written out, clause by clause, in
//! the specification that ships beside it:
//! [`crates/markdown/SPEC.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/markdown/SPEC.md).
//! What follows is that law in summary.
//!
//! # Stand-off first, claims second
//!
//! The slicer is a stand-off markup engine: the document's bytes are
//! never touched, and everything the crate knows is a typed annotation
//! over a **range** of them. [`analyze`] returns that layer as a
//! [`Document`] — sections, units, citations, and the rows that lifted
//! nothing — and [`render`] projects it into claims. [`slice_markdown`]
//! is the two of them in a row, and remains the whole surface a caller
//! who only wants triples needs.
//!
//! # A codec, not an index
//!
//! The projection is the encode half of a codec: the emitted spans
//! cover **every byte** of the source. A unit carries its text over its
//! byte span; a section carries its own heading or movement line as a
//! typed verbatim literal over that line's span; and every maximal run
//! of bytes neither covers — a blank run, a horizontal rule, a table
//! row, the newline a split cut landed on — is a **structure node**
//! carrying its bytes the same way. [`reconstruct`] is the decode half:
//! it writes each span's bytes at its offset, requires the cover whole,
//! admits an overlap only where a `continues` edge declares it and the
//! shared bytes agree, and proves the result against the document
//! node's own `sourceDigest`. A graph and its document are therefore
//! two spellings of the same bytes, and either proves the other.
//!
//! Every verbatim literal is **typed**, never plain, so what a
//! full-text or embedding index selecting plain strings sees stays
//! exact: one text per unit, one heading's words per section, and not
//! a byte of structure. The heading's words are plain because they are
//! content — an index that never saw a chapter title would report
//! absence for the densest text a document carries — while the marks,
//! the whitespace and the newline of the heading line travel only in
//! its typed verbatim literal.
//!
//! A [`Document`] carries the [`Profile`] it was admitted under
//! ([`Document::profile`]), and [`render`] takes the document alone.
//! That is not a convenience: the projection's infallibility rests on
//! every law it applies having been answered for on these bytes, and a
//! profile passed in separately would be a law nothing checked — an
//! anchor admitted as a literal because no canon base was declared
//! would mint an unchecked IRI under a base handed in later.
//!
//! The order is the point. The model is the finding; the graph is one
//! view of it. A consumer that wants to ask which unit covers byte
//! 4,821 ([`Document::unit_at`]), which units a byte range touches
//! ([`Document::covering`]), how two spans lie against each other
//! ([`span_relation`], the thirteen Allen interval relations), what a
//! unit's exact quote and surrounding context are ([`Unit::anchor`]),
//! or which concordance rows named verses this document does not carry
//! ([`Document::unmatched_citations`]) asks the model, and never parses
//! a triple to do it.
//!
//! # The dialect
//!
//! One document node; one section node per ATX heading (`#` through
//! `######`) and per movement marker (`⁂ *name*`, U+2042, which sits one
//! level under the nearest heading so consecutive movements are
//! siblings); and one unit node per numbered verse (`12. text`) or
//! blank-line paragraph. Horizontal rules and table rows are structure,
//! not units. A unit carries exactly one plain `xsd:string` literal, the
//! verbatim byte span of the source, plus its byte span, its scalar
//! span, its content digest, its ordinal, its section, and its heading
//! lineage as typed literals, so a text index sees one text per unit and
//! a reader can always get back to the exact bytes — and prove, from the
//! digest, that the bytes it got back are the bytes the node was minted
//! over.
//!
//! Structure is recognized on a line's trimmed text, so a document
//! written with CRLF endings slices into the structure its LF twin
//! slices into while every span still carries the document's own bytes,
//! the `\r` among them; and a verse number is a `u64`, so a longer run
//! of digits is no verse number at all and the line stays a paragraph.
//! The leading edge is bounded rather than trimmed: a heading, a
//! movement marker and a verse number are read behind up to **three**
//! leading spaces, while four or more — or a tab anywhere in that run,
//! which CommonMark expands to column four — open no marker and leave
//! the line as ordinary content. A byte order mark opening the document
//! is a statement about the encoding, so the first line's structure is
//! read after it while every span still counts the document's own
//! bytes; anywhere else the mark is ordinary content. All three are
//! read for recognition alone: the `\r`, the leading spaces and the
//! mark are exactly where the source put them, in every span and in
//! every literal.
//!
//! Everything in that paragraph is Markdown, and it is all in one
//! module — the crate's `dialect`, internal and documented at length in
//! the source. The split, the identities, the containment lattice, and
//! the projection know nothing about a heading or a verse, and the next
//! structured format plugs in at that seam.
//!
//! # The split
//!
//! A unit over `max_bytes` splits into pieces of at most that many
//! bytes, with no exception. Each cut falls at the last newline at or
//! before the bound — the cut lands *on* that newline and no piece
//! carries it — else at the last scalar boundary at or before the
//! bound. A continuation reaches back `overlap` bytes, snapped backward
//! to a line start, else to a scalar boundary, and never before the
//! unit's own start. A cut never falls inside a scalar and a split never
//! crosses a heading. `max_bytes` is at least [`MIN_MAX_BYTES`] — the
//! widest UTF-8 scalar — and `overlap` sits strictly under it.
//!
//! # The concordance
//!
//! A `## Concordance` table (`| Verses | Canon source | Anchors |`)
//! lifts into citation triples from each verse in a range to its
//! anchors. *Inside* the concordance is containment, not innermost: a
//! concordance organised into subsections holds its rows at a depth, and
//! a row at **any** depth under the heading is a citation row, while a
//! table no concordance section holds is structure and lifts nothing. A
//! row's cells are delimited by its **unescaped** pipes only — `\|` is a
//! literal `|` in a cell and `\\` a literal `\`, and any other backslash
//! is content — so a path or a note may carry a pipe. Each row's lift
//! onto one verse is also its own
//! content-addressed **citation node**, which `rdf:reifies` the RDF 1.2
//! triple term `<<( <unit> <cites> <anchor> )>>` and carries that row's
//! source paths — so a verse two rows cover keeps each row's paths
//! beside that row's anchors, which a flat projection could not say.
//! Every citation node also states its class and a back-edge to the unit
//! it is an edge of, and states them whatever its row lifted: a row that
//! names sources and **no** anchors reifies nothing, and those two lines
//! are what keep its node — and so its sources — reachable from the unit
//! rather than emitted into a corner of the graph nothing points at. A
//! concordance may cover a canon wider than the document that carries
//! it: a row whose verses are all elsewhere lifts nothing here and is
//! **not** an error — it is reported as data, along with any row too
//! malformed to read at all.
//!
//! # Identity
//!
//! The output is a pure, deterministic function of the bytes and a
//! declared [`Profile`]: the same input slices to byte-identical claims
//! on every target, and every parameter of the law — the canon base
//! among them — is inside [`Profile::contract_id`], so a change re-mints
//! it rather than drifting.
//!
//! A unit's IRI is `<node base>unit:sha256:<hex>`, the hex being the
//! SHA-256 of a length-prefixed preimage of the kind, the source id,
//! the profile's **chunking** id, the byte span, the digest algorithm
//! tag, and the SHA-256 of the span's bytes. Two byte-identical paragraphs in
//! one document are two nodes, because the span is inside the identity;
//! an insertion moves every later span and re-mints every later unit
//! while leaving their text untouched; a same-length substitution
//! re-mints only the unit it touches and moves no boundary. The digest
//! algorithm is inside both the preimage and the IRI, so another
//! producer can mint the same shape under another algorithm without
//! redefining the preimage.
//!
//! A citation node is minted the same way over the pair it names — the
//! concordance row's own line span, and a digest of that line together
//! with the unit's IRI and the anchor terms the row mints — so a row
//! that lifts onto two verses is two nodes, a unit that re-mints
//! re-mints every citation of it, and a row read under two canon bases
//! is two nodes rather than one node reifying two different triples.
//!
//! # Two preimages, three ids, and which is which
//!
//! One preimage cannot do both jobs, so there are two.
//! [`Profile::chunking_bytes`] states only what decides where a unit
//! starts and ends: the name, the version, the dialect grammar, and the
//! split law with its constants. [`Profile::emission_bytes`] is those
//! bytes verbatim followed by everything else that decides a byte of the
//! graph — the vocabulary, the canon base (its absence stated, not
//! implied), the concordance lift, the identity formulas and the
//! emission law.
//!
//! From them, three ids, and no two of them are ever equal:
//!
//! * [`Profile::chunking_id`], over the chunking preimage, is the third
//!   field of every node identity. A node is addressed by the law that
//!   cut it, so declaring a canon base or renaming a predicate leaves
//!   every unit and section where it was and the two graphs merge.
//! * [`Profile::contract_id`] is the law id, over the emission preimage,
//!   and it is what the graph states as `sliceProfile`. Two runs that
//!   agree on it agree on **every byte they emit** — which is why the
//!   canon base is inside it: a declared base turns every citation
//!   object from a typed literal into a minted IRI.
//! * [`Profile::purremb_chunking_stage`] carries the chunking preimage
//!   as a PURREMB stage, whose canonical form is TLV-framed and which an
//!   embedding family therefore *can* reproduce — the id derived from it
//!   is the one a chunk target carries. Neither of the other two is a
//!   chunking-stage id and no family can derive them; a consumer that
//!   wires one into a family has named an id nothing on the other side
//!   can check.
//!
//! The split is what a consumer feels. Embeddings are addressed by the
//! chunking id, so they survive a renamed term and a newly declared
//! canon base and are invalidated exactly when a unit's bytes move.
//!
//! [`Unit::text_chunk_target`] hands a unit over as the kernel's own
//! chunk subject, and [`verify_unit`] proves a unit against bytes by
//! delegating to the kernel's reference verification law, so this crate
//! and a `.purremb` consumer refuse the same bytes for the same reason.
//! [`Document::byte_to_scalar`] and [`Document::scalar_to_byte`] convert
//! between the bytes the identities are in and the scalars a host
//! indexes text by.
//!
//! # It mints no vocabulary
//!
//! PurRDF is not an ontology. Every class, predicate, and datatype IRI
//! this crate emits, and the base under which it mints node IRIs, is
//! **caller-supplied configuration** in a [`Vocabulary`]; there is no
//! default namespace and no fabricated fallback. [`Vocabulary::under`]
//! derives a whole vocabulary from one base IRI with the crate's local
//! names, and a caller who wants other IRIs sets the fields directly.
//! [`Vocabulary::standard`] derives it from the one namespace the
//! specification designates for documents meant to be *exchanged* — an
//! opinion about interchange, asked for by name, never reached for on a
//! caller's behalf. The vocabulary is part of the profile's identity:
//! the same law under two vocabularies is two profiles, and the local
//! names are inside it beside the base, so a renamed term is a law that
//! says it changed.
//!
//! No derived IRI wears two roles. The classes, the predicates and the
//! datatypes are three disjoint sets — a heading's text is carried by
//! `heading` and typed with `headingText` — because a namespace offered
//! for interchange has to be describable, and no OWL or SHACL document
//! can declare one IRI both an `owl:DatatypeProperty` and an
//! `rdfs:Datatype`. A caller setting the fields itself is sovereign over
//! its own terms and may spend fewer of them.
//!
//! Caller-supplied is not unchecked. Every IRI a caller states — each
//! field of the vocabulary, the source id, the canon base, and every
//! IRI a concordance anchor mints under that base — must be an
//! **absolute** IRI under the workspace IRI law, which this crate
//! reaches through `purrdf-core` so that it is asking the same question
//! the kernel will ask when it interns the result. A relative IRI would
//! otherwise slice whole and be refused a stage later, far from the
//! field that wrote it.
//!
//! That question has two halves and they are refused apart. A string
//! the law reads whole and finds scheme-less is *relative*, and the
//! remedy is to write it absolute. A string the law cannot read at all
//! is *malformed*, and the refusal carries the law's own finding —
//! which byte, and what about it — because this crate does not own that
//! law and has no business rewording it. `https://example.org/%` is a
//! truncated percent-encoding, not an id "with no scheme".
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/markdown.html>

#![forbid(unsafe_code)]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]

mod claims;
mod decode;
mod dialect;
mod error;
mod identity;
mod model;
mod profile;
mod split;
pub mod syntax;
pub use syntax::{
    AuthoringDocument, CodeSpanLimits, SyntaxDocument, SyntaxError, SyntaxLimits, authoring,
    replace_code_spans, syntax,
};

use purrdf_core::{BaseIri, parse_iri};

pub use crate::claims::render;
pub use crate::decode::{
    DecodeError, ReconstructError, VerbatimSpan, decode_document, reconstruct,
};
pub use crate::error::MarkdownError;
pub use crate::identity::{citation_iri, section_iri, structure_iri, unit_iri};
pub use crate::model::{
    CONTEXT_BYTES, Citation, ContentAnchor, Document, MalformedRow, RowDefect, Section, Span,
    SpanRelation, Unit, span_relation, verify_unit,
};
pub use crate::profile::{
    PURREMB_PARAMETER_ENCODING, Profile, STANDARD_NAMESPACE, SourceDocument, Vocabulary,
};

/// The default byte bound: a unit over this many bytes splits.
pub const DEFAULT_MAX_BYTES: usize = 2048;
/// The least byte bound a profile may declare: the widest UTF-8 scalar
/// is four bytes, and no piece is ever over the bound, so a smaller
/// bound could not be honoured without cutting inside a scalar.
pub const MIN_MAX_BYTES: usize = 4;
/// The default overlap: the continuation of a split reaches back this
/// many bytes, snapped backward to a newline.
pub const DEFAULT_OVERLAP: usize = 128;
/// The digest algorithm tag carried inside every unit and section
/// identity, in both the preimage and the IRI.
pub const DIGEST_ALGORITHM: &str = "sha256";

/// `xsd:hexBinary`, the datatype of a unit's content digest stated as
/// data. The lexical form is the same lowercase hex the unit's IRI
/// carries, so a consumer compares the two without re-encoding either.
pub use purrdf_core::datatype::XSD_HEX_BINARY;
/// `xsd:integer`, the datatype of every ordinal, level, byte offset, and
/// scalar offset.
pub use purrdf_core::datatype::XSD_INTEGER;
/// `rdf:reifies`, the RDF 1.2 predicate binding a citation node to the
/// triple term it reifies. Like [`RDF_TYPE`] it is the standard's IRI
/// and never a vocabulary field: reification is a shape of the data
/// model, not a term a deployment gets to rename.
pub use purrdf_core::vocab::rdf::REIFIES as RDF_REIFIES;
/// `rdf:type`, one of the four IRIs the slicer emits that are the
/// standard's, not the caller's.
pub use purrdf_core::vocab::rdf::TYPE as RDF_TYPE;

/// Which node a claim describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    /// The document node.
    Document,
    /// A heading or movement section.
    Section,
    /// A verse, a paragraph, or one piece of an oversize unit.
    Unit,
    /// A structure node: a maximal run of bytes no unit span and no
    /// heading line covers, carried verbatim so the graph decodes back
    /// to the source.
    Structure,
}

/// One node's triples, rendered as sorted N-Triples lines (valid
/// Turtle; declare `text/turtle` to a consumer).
///
/// [`Self::subject`] names the node the claim is *about*. A unit's claim
/// also carries the triples of the citation nodes minted for the rows
/// that lifted onto it — a citation is an edge of the unit and nothing
/// asks after it on its own, so it travels with the unit rather than
/// becoming a claim a consumer has to join back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The triples, one per line, sorted bytewise, each ending in `\n`.
    pub turtle: String,
    /// The node's IRI.
    pub subject: String,
    /// The node's kind.
    pub kind: ClaimKind,
    /// The node's byte span in the source (absent for the document).
    pub span: Option<(u64, u64)>,
}

/// Reads a Markdown document into the typed stand-off model under a
/// profile: the seam every refusal is stated at.
///
/// This is where the crate answers for its inputs — the profile, the
/// source id, the encoding, and every concordance anchor the document
/// names under a declared canon base — so that everything downstream of
/// it is total. [`render`] cannot fail because a [`Document`] cannot
/// exist without having passed here **and** carries the very profile it
/// passed under: the projection reads its law off the document
/// ([`Document::profile`]) and is offered no way to be handed another.
///
/// The result is deterministic in the bytes and the profile, and it
/// holds no copy of the text: it borrows the bytes it was analyzed
/// over, and every span indexes them. The profile it does keep is a
/// clone, so the model outlives the caller's binding of it.
///
/// # The anchor lift is checked, not trusted
///
/// With a canon base declared, every anchor of the concordance is
/// walked before a model exists, and `base ++ anchor` — the very string
/// the projection will write — must be an absolute IRI under the
/// workspace law **and** lie under the base. Containment is
/// [`BaseIri::relativize`], the one containment surface the law
/// offers: the minted IRI is under the base exactly when a relative
/// spelling of it against that base exists, which is decided by
/// round-tripping that spelling back through RFC-3986 resolution
/// rather than by comparing strings. That rule is chosen because it is
/// the only one that answers for a **fragment** base:
/// `https://example.org/canon#` ++ `tide-line` relativizes to
/// `#tide-line` and is admitted, while a prefix test would have had to
/// special-case the `#` and a resolution test would have thrown it
/// away. It is also what closes the two escapes a character blacklist
/// cannot see, both of them spelled in perfectly lawful IRI
/// characters: an anchor that climbs out of a path base (`../x` under
/// `https://example.org/canon/` resolves to `https://example.org/x`,
/// which has no relative spelling against the base) and an anchor that
/// extends the base's own host into a different authority
/// (`.elsewhere.example/x` concatenated onto `https://example.org`
/// lands on `example.org.elsewhere.example`). Both are refused.
///
/// Nothing about the anchor's *bytes* is refused: an anchor is checked
/// only against the IRI it would mint, so the law is IRI-lawfulness
/// and never ASCII. Without a canon base nothing is minted and no
/// anchor is refused at all — it is a typed literal, and arbitrary
/// bytes are legal there.
///
/// # Errors
///
/// Every IRI a caller states is asked the same two-part question, and
/// the two halves are answered apart: a string the workspace IRI law
/// reads whole and finds scheme-less is **relative**, and a string it
/// cannot read at all is **malformed**, which is a finding only that
/// law can word and which every malformed refusal here carries as its
/// `cause`. One message never wears both hats.
///
/// The profile is answered for first.
/// [`MarkdownError::InvalidVocabulary`] when one of its IRIs is empty,
/// cannot be written as an IRI reference, or carries no scheme;
/// [`MarkdownError::MalformedVocabulary`] when one of them is no IRI
/// reference at all; [`MarkdownError::InvalidProfileName`] when its
/// name carries a control character, which the line-oriented stage
/// description of [`Profile::chunking_bytes`] cannot frame;
/// [`MarkdownError::InvalidMaxBytes`] when its byte bound is under
/// [`MIN_MAX_BYTES`], a bound no split could honour without cutting
/// inside a scalar; [`MarkdownError::InvalidOverlap`] when its overlap
/// is not strictly under that bound;
/// [`MarkdownError::InvalidCanonBase`] when it declares a canon base
/// that carries no scheme, and
/// [`MarkdownError::MalformedCanonBase`] when the base it declares —
/// the empty one among them — is no IRI reference at all.
///
/// Last, the codec holds itself to its own law:
/// [`MarkdownError::CoverDefect`] when the spans the projection would
/// emit do not decode back to these very bytes under the kernel's
/// cover law. That refusal names a defect in this crate, never in the
/// document, and it is checked in every build — a cover defect a
/// consumer's decode discovers is a silent drop that already shipped.
///
/// Then the document. [`MarkdownError::EmptySourceId`] when the id is
/// empty, which would be written `<>` and name no document;
/// [`MarkdownError::InvalidSourceId`] when the id cannot be written
/// inside `<` and `>`; [`MarkdownError::RelativeSourceId`] when it can
/// but carries no scheme; [`MarkdownError::MalformedSourceId`] when it
/// is no IRI reference at all; [`MarkdownError::InvalidUtf8`] when the
/// bytes are not UTF-8.
///
/// Then, only under a declared canon base, the concordance:
/// [`MarkdownError::InvalidAnchor`] when an anchor mints no lawful IRI
/// under that base, or mints one outside it, naming the anchor and the
/// verse range of the row that wrote it.
pub fn analyze<'a>(
    doc: &SourceDocument<'a>,
    profile: &Profile,
) -> Result<Document<'a>, MarkdownError> {
    analyze_with_limits(doc, profile, SyntaxLimits::unbounded())
}

/// Analyze through the shared native syntax scanner with explicit caller limits.
/// The source-syntax model can also be retained and projected with `analyze_syntax`.
pub fn analyze_with_limits<'a>(
    doc: &SourceDocument<'a>,
    profile: &Profile,
    limits: SyntaxLimits,
) -> Result<Document<'a>, MarkdownError> {
    let canon = profile::validate_profile(profile)?;
    validate_source_id(doc.id)?;
    let text = std::str::from_utf8(doc.bytes).map_err(|e| MarkdownError::InvalidUtf8 {
        valid_up_to: e.valid_up_to(),
    })?;
    let syntax = syntax(text, limits).map_err(MarkdownError::Syntax)?;
    analyze_syntax_validated(doc.id, &syntax, profile, canon.as_ref())
}

/// Project an already admitted syntax model without parsing Markdown again.
/// Source bytes come from that model, so ranges cannot be paired with another input.
pub fn analyze_syntax<'a>(
    id: &'a str,
    syntax: &SyntaxDocument<'a>,
    profile: &Profile,
) -> Result<Document<'a>, MarkdownError> {
    let canon = profile::validate_profile(profile)?;
    validate_source_id(id)?;
    analyze_syntax_validated(id, syntax, profile, canon.as_ref())
}

fn validate_source_id(id: &str) -> Result<(), MarkdownError> {
    if id.is_empty() {
        return Err(MarkdownError::EmptySourceId);
    }
    if let Some(found) = id.chars().find(|c| claims::iri_forbids(*c)) {
        return Err(MarkdownError::InvalidSourceId { found });
    }
    if let Err(defect) = profile::absolute_iri(id) {
        return Err(match defect {
            profile::NotAbsolute::SchemeLess => {
                MarkdownError::RelativeSourceId { id: id.to_owned() }
            }
            profile::NotAbsolute::Malformed(cause) => MarkdownError::MalformedSourceId {
                id: id.to_owned(),
                cause,
            },
        });
    }
    Ok(())
}

fn analyze_syntax_validated<'a>(
    id: &'a str,
    syntax: &SyntaxDocument<'a>,
    profile: &Profile,
    canon: Option<&BaseIri>,
) -> Result<Document<'a>, MarkdownError> {
    let text = syntax.source();
    let reading = dialect::markdown::read(syntax);
    if let Some(base) = canon {
        validate_anchors(&reading, base)?;
    }
    let document = Document::assemble(id, text, &reading, profile);
    // The write side of the codec, held in every build: a document is
    // admitted only if the spans its projection will emit decode back
    // to these very bytes under the kernel's cover law. A defect here
    // is this crate's, and it is refused loudly at the seam rather
    // than shipped as a graph a consumer's decode discovers to be
    // unlawful.
    decode::verify_cover(&document)?;
    Ok(document)
}

/// Slices a Markdown document into claims under a profile: [`analyze`]
/// then [`render`].
///
/// The result is deterministic in the bytes and the profile. Claims
/// come in document order: the document node first, then sections,
/// units and structure nodes interleaved as they occur.
///
/// Every refusal is stated before any claims are published, and
/// nothing is ever dropped quietly: a document either slices whole or
/// names why it could not. A caller who wants more of the document than
/// the graph carries — the containment lattice, a unit's content anchor,
/// the rows that lifted nothing and the rows too malformed to read —
/// calls [`analyze`] and keeps the model.
///
/// # Errors
///
/// Exactly [`analyze`]'s, in exactly that order: the projection adds
/// none.
pub fn slice_markdown(
    doc: &SourceDocument<'_>,
    profile: &Profile,
) -> Result<Vec<Claim>, MarkdownError> {
    let document = analyze(doc, profile)?;
    Ok(render(&document))
}

/// Every anchor the concordance names, checked against the IRI it
/// would mint, before a model exists.
///
/// The whole table is walked, not only the rows whose verses this
/// document happens to carry: a row that names an anchor no IRI can be
/// minted from is a defect of the document either way, and refusing it
/// where it is written is what keeps a later edit — one that adds the
/// missing verse — from turning a silent row into a sudden refusal.
fn validate_anchors(reading: &dialect::Reading, base: &BaseIri) -> Result<(), MarkdownError> {
    for row in &reading.rows {
        for anchor in &row.anchors {
            // The projection's own string, built the projection's own way.
            let minted = format!("{}{anchor}", base.as_str());
            let under_base = parse_iri(&minted).is_ok_and(|iri| base.relativize(&iri).is_some());
            if !under_base {
                return Err(MarkdownError::InvalidAnchor {
                    anchor: anchor.clone(),
                    verses: (row.first, row.last),
                });
            }
        }
    }
    Ok(())
}
