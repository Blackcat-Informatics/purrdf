// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Caller-invoked blank-node recourse: RDF 1.2 **skolemization** and
//! **deskolemization** over the frozen IR, plus the shared whole-dataset
//! term-rewrite driver that `canonical_relabel` (see [`super::canon`]) rides on.
//!
//! Serializer egress is total: a blank label illegal in the target syntax's
//! alphabet is escaped into it (see [`crate::blank_label`]), deterministically
//! and injectively, so no dataset fails to serialize. A caller who wants the
//! labels in the document to be of their own choosing — rather than the
//! escape's mechanical rewrite of, say, a JSON-LD `_:has space` — rewrites the
//! dataset first, with one of two explicit, deterministic operations:
//!
//! - [`crate::canonical_relabel`]: relabel every blank to its canonical
//!   decimal label (its position: a legal `BLANK_NODE_LABEL`).
//! - [`skolemize`]: replace every blank node with an IRI under the
//!   caller-supplied authority's `/.well-known/genid/` space, per the RDF 1.2
//!   *Replacing Blank Nodes with IRIs* section (the `genid` well-known URI
//!   suffix, RFC 8615). [`deskolemize`] is its exact inverse.
//!
//! Both are NEW-dataset operations, never serializer modes: the input dataset is
//! untouched, and the serializers keep exactly one behavior.
//!
//! # The authority is caller-supplied — PurRDF mints nothing
//!
//! Skolem IRIs live under an authority the CALLER controls (RDF 1.2: "systems
//! wishing to do this SHOULD mint a new, globally unique IRI"). PurRDF is not an
//! ontology and owns no IRI space, so there is no default authority: an empty,
//! whitespace-bearing, or non-IRI-shaped authority is a hard
//! [`SkolemError::InvalidAuthority`], never a fabricated fallback.
//!
//! # The genid segment encoding
//!
//! A skolem IRI is `{authority}/.well-known/genid/{encoded}`, where `encoded`
//! captures the blank node's `(label, scope)` pair injectively and reversibly
//! using only IRI-path-segment-safe bytes (ASCII alphanumerics and `-`; no
//! percent-encoding, so no interaction with IRI normalizers):
//!
//! ```text
//! encoded  ::= "s" scope "-" body
//! scope    ::= "0" | [1-9] [0-9]*     (canonical decimal of the u32 scope ordinal)
//! body     ::= ( verbatim | escape )*
//! verbatim ::= [0-9A-Za-z]            (a label UTF-8 byte that is ASCII alphanumeric)
//! escape   ::= "-" hex hex            (any other label UTF-8 byte)
//! hex      ::= [0-9a-f]               (lowercase only)
//! ```
//!
//! The form is canonical and therefore unambiguous: the scope's digit run is
//! terminated by the mandatory `-` separator; inside `body` every `-` introduces
//! exactly two hex digits, so the byte stream parses left-to-right without
//! backtracking; and the canonicality rules — no leading zero in `scope`,
//! lowercase hex only, an ASCII-alphanumeric byte MUST be verbatim (never
//! escaped), and the decoded bytes must be valid UTF-8 — mean every `(label,
//! scope)` has exactly one encoding and [`deskolemize`] rejects everything
//! outside that image as [`SkolemError::MalformedGenid`] (corrupt input is
//! refused, never silently passed through).
//!
//! # Determinism
//!
//! Both operations are pure functions of `(dataset, authority)`: no RNG, no
//! UUIDs, no clocks. Skolemizing the same dataset under the same authority
//! always yields the same dataset.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::sync::Arc;

use purrdf_hash::hex::nibble_canonical;

use crate::{DatasetView, RdfLiteral, TermGuard};

use super::builder::RdfDatasetBuilder;
use super::dataset::{QuadHandle, QuadIds, RdfDataset, TermRef};
use super::term::{BlankScope, TermId};
use super::term_walk::{Nested, try_fold_nested, visit_nested};

/// The well-known path (RFC 8615) under which skolem IRIs are minted, including
/// both surrounding separators: a skolem IRI is
/// `{authority}{GENID_WELL_KNOWN_PATH}{encoded}`.
pub const GENID_WELL_KNOWN_PATH: &str = "/.well-known/genid/";

/// Why [`skolemize`] / [`deskolemize`] refused.
///
/// Every variant is a refusal of the OPERATION, not a degraded output: no
/// variant leaves a partially rewritten dataset behind.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SkolemError {
    /// The rewritten dataset could not be frozen with its original diagnostic.
    Invalid(crate::RdfDiagnostic),
    /// Logical capacity or physical storage refusal during the rewrite.
    Storage(purrdf_lex::allocation::StorageError),
    /// The caller-supplied authority cannot prefix an IRI: empty, whitespace or
    /// control characters, characters the IRI grammar forbids, a `#` or `?`
    /// (either would land the minted genid path inside a fragment or query
    /// string rather than a well-known path), no scheme, or a trailing `/`
    /// (the operation supplies the path separator itself). PurRDF hardcodes no
    /// default authority, so there is no fallback.
    InvalidAuthority {
        /// The authority exactly as supplied.
        authority: Box<str>,
        /// Which rule it violated.
        reason: &'static str,
    },
    /// The [`skolemize`] input already carries an IRI under the caller's
    /// `/.well-known/genid/` space. Accepting it would make skolemization
    /// non-injective — a pre-existing genid IRI and a freshly skolemized blank
    /// would be indistinguishable to [`deskolemize`] — so the dataset is refused.
    ReservedGenid {
        /// The offending IRI, in full.
        iri: Box<str>,
    },
    /// A [`deskolemize`] input IRI under the caller's genid space whose final
    /// segment does not decode under the documented grammar. Corrupt input is a
    /// hard error, never silently passed through.
    MalformedGenid {
        /// The offending IRI, in full.
        iri: Box<str>,
        /// Which grammar rule the segment violated.
        reason: &'static str,
    },
    /// A [`deskolemize`] input carries a genid IRI under the caller's authority
    /// in a position that cannot hold a blank node — a predicate slot (of a
    /// quad, an annotation, or a quoted triple) or a literal's datatype.
    /// [`skolemize`] can never produce such a dataset (blanks are illegal in
    /// those positions), so the input is corrupt and refused.
    GenidInIriOnlyPosition {
        /// The offending IRI, in full.
        iri: Box<str>,
    },
    /// A [`deskolemize`] input genid IRI decodes to a `(label, scope)` the
    /// dataset ALREADY carries as a live blank node. Decoding it would silently
    /// conflate two distinct nodes into one, so the operation refuses instead.
    BlankCollision {
        /// The decoded label.
        label: Box<str>,
        /// The decoded scope.
        scope: BlankScope,
    },
}

impl std::fmt::Display for SkolemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::InvalidAuthority { authority, reason } => write!(
                f,
                "the skolem authority {authority:?} is unusable: {reason}; PurRDF mints no \
                 default authority, so the caller must supply an absolute IRI prefix"
            ),
            Self::ReservedGenid { iri } => write!(
                f,
                "the dataset already carries <{iri}> under the supplied authority's \
                 {GENID_WELL_KNOWN_PATH} space; skolemizing it would make the operation \
                 non-invertible, so the dataset is refused"
            ),
            Self::MalformedGenid { iri, reason } => write!(
                f,
                "the genid IRI <{iri}> under the supplied authority does not decode under the \
                 skolem segment grammar ({reason}); corrupt input is refused, not passed through"
            ),
            Self::GenidInIriOnlyPosition { iri } => write!(
                f,
                "the genid IRI <{iri}> under the supplied authority appears in a position that \
                 cannot hold a blank node (a predicate or a literal datatype); no skolemization \
                 can have produced it there, so the input is corrupt and refused"
            ),
            Self::BlankCollision { label, scope } => write!(
                f,
                "deskolemizing would mint blank node ({label:?}, scope {}) which the dataset \
                 already carries; decoding would silently conflate two distinct nodes, so the \
                 operation refuses",
                scope.ordinal()
            ),
        }
    }
}

impl std::error::Error for SkolemError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

thin_rust_error::variant_from!(SkolemError {
    Storage(purrdf_lex::allocation::StorageError),
    Invalid(crate::RdfDiagnostic)
});

/// Validate the caller-supplied authority and return the full genid prefix
/// `{authority}/.well-known/genid/`.
fn genid_prefix(authority: &str) -> Result<String, SkolemError> {
    let refuse = |reason: &'static str| SkolemError::InvalidAuthority {
        authority: authority.into(),
        reason,
    };
    if authority.is_empty() {
        return Err(refuse("it is empty"));
    }
    if authority
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(refuse("it contains whitespace or control characters"));
    }
    if authority
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '{' | '}' | '|' | '^' | '`' | '\\'))
    {
        return Err(refuse("it contains a character the IRI grammar forbids"));
    }
    if authority.contains('#') {
        return Err(refuse(
            "it contains '#' (the genid path would land inside the fragment, not a well-known \
             path)",
        ));
    }
    if authority.contains('?') {
        return Err(refuse(
            "it contains '?' (the genid path would land inside the query string, not a \
             well-known path)",
        ));
    }
    // Decided by the workspace's one IRI layer. The RFC 3986 §3.1 scheme
    // production used to be retyped here; a second copy of it is free to drift
    // from the one every parser and serializer applies, and the whole point of
    // this check is that the genid prefix agrees with them.
    let parsed = purrdf_iri::parse(authority).map_err(|_| refuse("it is not a legal IRI"))?;
    if !parsed.has_scheme() {
        return Err(refuse(
            "it has no IRI scheme (an absolute IRI must begin `scheme:`)",
        ));
    }
    if authority.ends_with('/') {
        return Err(refuse(
            "it ends with '/' (the operation supplies the path separator itself)",
        ));
    }
    Ok(format!("{authority}{GENID_WELL_KNOWN_PATH}"))
}

/// Append `bytes` to `out` in the blank-label escape alphabet: every ASCII-alphanumeric
/// byte passes through, every other byte becomes `-` plus two lowercase hex digits.
///
/// This is the workspace's one implementation of the `-xx` escape (the genid path
/// segment here and the rule engine's minted-blank tags in `purrdf-shapes` both use it).
/// The encoding is injective because `-` itself is escaped (`-2d`), so each `-` in the
/// output opens a fixed-width escape; the output matches `[A-Za-z0-9-]*` and is undone by
/// the strict lowercase decoder behind [`deskolemize`].
pub fn escape_label_bytes_into(bytes: &[u8], out: &mut String) {
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() {
            out.push(char::from(byte));
        } else {
            out.push('-');
            purrdf_hash::hex::encode_into(&[byte], out);
        }
    }
}

/// Encode a blank node's `(label, scope)` as the canonical genid path segment
/// (see the module documentation for the grammar and the injectivity argument).
fn encode_blank(label: &str, scope: BlankScope) -> String {
    let mut out = String::with_capacity(label.len() + 8);
    out.push('s');
    let _ = write!(out, "{}", scope.ordinal());
    out.push('-');
    escape_label_bytes_into(label.as_bytes(), &mut out);
    out
}

/// Decode a canonical genid path segment back to `(label, scope)`, rejecting
/// (with the violated rule) everything outside [`encode_blank`]'s image.
fn decode_blank(encoded: &str) -> Result<(String, BlankScope), &'static str> {
    let rest = encoded
        .strip_prefix('s')
        .ok_or("the segment does not start with 's'")?;
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let digits = &rest[..digits_end];
    if digits.is_empty() {
        return Err("the scope has no digits");
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return Err("the scope has a leading zero (non-canonical)");
    }
    let scope: u32 = digits
        .parse()
        .map_err(|_| "the scope does not fit in u32")?;
    let body = rest[digits_end..]
        .strip_prefix('-')
        .ok_or("the scope is not followed by the '-' separator")?;

    let bytes = body.as_bytes();
    let mut label_bytes: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'-' => {
                let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2)) else {
                    return Err("a '-' escape is not followed by two hex digits");
                };
                let (Some(hi), Some(lo)) = (nibble_canonical(hi), nibble_canonical(lo)) else {
                    return Err("a '-' escape carries a non-lowercase-hex digit");
                };
                let byte = hi * 16 + lo;
                if byte.is_ascii_alphanumeric() {
                    return Err("an ASCII-alphanumeric byte is escaped (non-canonical)");
                }
                label_bytes.push(byte);
                i += 3;
            }
            c if c.is_ascii_alphanumeric() => {
                label_bytes.push(c);
                i += 1;
            }
            _ => return Err("the body carries a byte outside the segment alphabet"),
        }
    }
    let label = String::from_utf8(label_bytes)
        .map_err(|_| "the escaped label bytes are not valid UTF-8")?;
    Ok((label, BlankScope(scope)))
}

/// How a whole-dataset rewrite maps the two leaf term kinds a rewrite may
/// touch. [`rebuild_dataset`] drives an implementation over every term surface
/// the dataset model exposes (quads, quoted-triple components, reifier
/// bindings, annotations, named-graph declarations, literal datatypes).
pub(crate) trait TermMapper<I = TermId> {
    /// The rewrite's refusal type.
    type Error: From<purrdf_lex::allocation::StorageError> + From<crate::RdfDiagnostic>;

    /// Map one blank node (identified by its source-dataset id and resolved
    /// `(label, scope)`) to a term interned in `builder`.
    fn map_blank(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        id: I,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, Self::Error>;

    /// Map one IRI to a term interned in `builder`. `iri_only` is `true` when
    /// the IRI sits in a position that cannot hold a blank node (a predicate
    /// slot or a literal's datatype), so a mapper that mints blanks from IRIs
    /// must refuse rather than produce an invalid dataset.
    fn map_iri(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        iri: &str,
        iri_only: bool,
    ) -> Result<TermId, Self::Error>;

    /// Observe a completed term rewrite without bypassing any positional check.
    /// Most callers need no mapping, so the default does no work.
    fn record_term(&mut self, _source: I, _target: TermId) {}

    /// Observe an IRI reached inside a composite literal. It may have no term
    /// ID in the source dictionary; only an interested recorder looks it up.
    fn record_embedded_iri(&mut self, _iri: &str, _target: TermId) {}

    /// Observe the implicit predicate after all reifier records have been
    /// inserted. Callers without mappings need no builder lookup.
    fn record_reifier_predicate(&mut self, _builder: &RdfDatasetBuilder) {}
}

/// Why a view-generic rewrite stopped: the mapper's refusal, the view's own read
/// failure, or an id that does not belong to the view.
#[derive(Debug)]
pub(crate) enum ViewRebuildError<E, R> {
    /// The mapper, builder or storage refusal.
    Mapper(E),
    /// The view could not read a term, a record or a graph declaration.
    Read(R),
    /// A literal's datatype id did not resolve to an IRI: the id was minted by
    /// another view.
    ForeignId,
}

/// Lift a builder or storage refusal into the mapper's refusal type.
fn mapper_error<T, E: From<T>, R>(error: T) -> ViewRebuildError<E, R> {
    ViewRebuildError::Mapper(error.into())
}

/// Re-intern the term at `id` of `view` into `builder`, routing blanks and IRIs
/// through `mapper`, through quoted-triple components and literal datatypes.
///
/// A triple term is re-interned over [`try_fold_nested`]'s work list: its subject,
/// predicate (an IRI-only position) and object, each fully before the next, then the
/// triple itself. Every term is reported to [`TermMapper::record_term`] as soon as its
/// own id exists, and the first refusal ends the walk.
fn reintern<D: DatasetView, M: TermMapper<D::Id>>(
    view: &D,
    builder: &mut RdfDatasetBuilder,
    id: D::Id,
    mapper: &mut M,
    iri_only: bool,
) -> Result<TermId, ViewRebuildError<M::Error, D::ReadError>> {
    try_fold_nested(
        (id, iri_only),
        &mut (builder, mapper),
        |(builder, mapper), (id, iri_only)| {
            let guard = view.resolve(id).map_err(ViewRebuildError::Read)?;
            let mapped = match guard.term() {
                TermRef::Iri(iri) => mapper
                    .map_iri(builder, iri, iri_only)
                    .map_err(ViewRebuildError::Mapper),
                TermRef::Blank { label, scope } => mapper
                    .map_blank(builder, id, label, scope)
                    .map_err(ViewRebuildError::Mapper),
                TermRef::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => {
                    let datatype_id = datatype;
                    let datatype_guard = view.resolve(datatype).map_err(ViewRebuildError::Read)?;
                    let TermRef::Iri(dt) = datatype_guard.term() else {
                        return Err(ViewRebuildError::ForeignId);
                    };
                    // Route the datatype through the mapper so an IRI-rewriting mapper
                    // gets to refuse it (`iri_only`); the returned id is the same one
                    // `intern_literal` re-derives from the string below.
                    let mapped_datatype = mapper
                        .map_iri(builder, dt, true)
                        .map_err(ViewRebuildError::Mapper)?;
                    mapper.record_term(datatype_id, mapped_datatype);
                    let lexical_form =
                        remap_composite_lexical(view, builder, lexical, dt, *mapper)?;
                    builder
                        .intern_literal(RdfLiteral {
                            lexical_form,
                            datatype: Some(dt.to_owned()),
                            language: language.map(str::to_owned),
                            direction,
                        })
                        .map_err(mapper_error)
                }
                TermRef::Triple { s, p, o } => {
                    return Ok(Nested::Triple((s, false), (p, true), (o, false)));
                }
            }?;
            mapper.record_term(id, mapped);
            Ok(Nested::Leaf(mapped))
        },
        |(builder, mapper), (id, _), s, p, o| {
            let mapped = builder.intern_triple(s, p, o).map_err(mapper_error)?;
            mapper.record_term(id, mapped);
            Ok(mapped)
        },
    )
}

/// Rewrite the terms a composite (`cdt:List` / `cdt:Map`) literal EMBEDS in its
/// lexical form through `mapper`, so a whole-dataset term rewrite reaches inside
/// literals instead of stopping at them.
///
/// A blank node written inside a composite literal is a blank node of the graph
/// (see [`crate::cdt_blank`]). A rewrite that renamed only the term-position
/// occurrences would leave the embedded one DANGLING — naming a label the
/// rewritten dataset no longer has — which is exactly what made
/// [`super::compare::datasets_isomorphic`] wrong for such a dataset. Embedded
/// IRIs go through [`TermMapper::map_iri`] for the mirror-image reason: a
/// skolemization that turned an embedded blank into a genid IRI would otherwise
/// not be invertible.
///
/// Any other datatype returns its lexical form unchanged and untouched.
fn remap_composite_lexical<D: DatasetView, M: TermMapper<D::Id>>(
    view: &D,
    builder: &mut RdfDatasetBuilder,
    lexical: &str,
    datatype: &str,
    mapper: &mut M,
) -> Result<String, ViewRebuildError<M::Error, D::ReadError>> {
    use std::collections::BTreeMap;

    use crate::blank_label::{LabelAlphabet, decode_blank_label};

    if !crate::cdt_blank::is_cdt_datatype(datatype) {
        return Ok(lexical.to_owned());
    }

    // The mapper is fallible and the rewriter's callbacks are not, so every
    // mapping is resolved UP FRONT and the rewrite is then a pure substitution.
    let mut blanks: BTreeMap<(String, BlankScope), String> = BTreeMap::new();
    for (label, scope) in crate::cdt_blank::cdt_embedded_blanks(lexical, datatype) {
        if blanks.contains_key(&(label.clone(), scope)) {
            continue;
        }
        // `intern_literal` interned every embedded pair, so this resolves; a pair
        // the source dataset does not hold names no node of it and is left alone.
        let value = crate::TermValue::Blank {
            label: label.clone(),
            scope,
        };
        let Some(id) = view
            .term_id_by_value(&value)
            .map_err(ViewRebuildError::Read)?
        else {
            continue;
        };
        let mapped = mapper
            .map_blank(builder, id, &label, scope)
            .map_err(ViewRebuildError::Mapper)?;
        mapper.record_term(id, mapped);
        blanks.insert((label, scope), element_text(builder, mapped));
    }

    let mut iris: BTreeMap<String, String> = BTreeMap::new();
    let mut failure: Option<M::Error> = None;
    let out = crate::cdt_blank::rewrite_cdt_terms(
        lexical,
        datatype,
        &mut |token| {
            let (label, scope) = decode_blank_label(token, LabelAlphabet::BlankNodeLabel);
            blanks.get(&(label.into_owned(), scope)).cloned()
        },
        &mut |iri, iri_only| {
            if failure.is_some() {
                return None;
            }
            if let Some(text) = iris.get(iri) {
                return Some(text.clone());
            }
            match mapper.map_iri(builder, iri, iri_only) {
                Ok(mapped) => {
                    mapper.record_embedded_iri(iri, mapped);
                    let text = element_text(builder, mapped);
                    iris.insert(iri.to_owned(), text.clone());
                    Some(text)
                }
                Err(err) => {
                    failure = Some(err);
                    None
                }
            }
        },
    );
    if let Some(err) = failure {
        return Err(ViewRebuildError::Mapper(err));
    }
    let changed = matches!(out, std::borrow::Cow::Owned(_));
    let out = out.into_owned();

    // A mapper that produced a token the composite grammar cannot hold would
    // corrupt the store silently. Refuse loudly instead — the rewrite is a
    // programming error in the mapper, not a property of the input data, and a
    // rewrite that changed nothing cannot have introduced one.
    assert!(
        !changed || purrdf_cdt::parse_cdt_by_iri(&out, datatype).is_ok(),
        "a term rewrite produced an ill-formed composite lexical form: {out}"
    );
    Ok(out)
}

/// The composite-lexical element text a mapped term is written back as: the
/// RDF 1.2 term syntax ([`purrdf_lex::term_syntax`]), which is also how the
/// composite canonical form spells an IRI.
fn element_text(builder: &RdfDatasetBuilder, id: TermId) -> String {
    use crate::blank_label::{LabelAlphabet, encode_blank_label};
    use purrdf_lex::term_syntax::{write_blank, write_iri};

    let mut out = String::new();
    match builder.resolve(id) {
        TermRef::Iri(iri) => write_iri(iri, &mut out),
        TermRef::Blank { label, scope } => write_blank(
            &encode_blank_label(label, scope, LabelAlphabet::BlankNodeLabel),
            &mut out,
        ),
        other => {
            unreachable!("a term rewrite may only produce an IRI or a blank node, got {other:?}")
        }
    }
    out
}

/// Rebuild `ds` as a NEW frozen dataset with every term routed through
/// `mapper`, preserving all statement surfaces: quads (with their source
/// locations), reifier bindings, annotations, and named-graph declarations.
///
/// The NON-SERIALIZED derived side tables survive the rewrite rather than
/// resetting: `ds`'s [`ContentIdScheme`](crate::ContentIdScheme) (and
/// derivation-predicate IRI, if configured) is read back via
/// [`RdfDataset::content_id_scheme`] and threaded onto the fresh builder via
/// [`RdfDatasetBuilder::with_content_addressing`], so `content_id`/`content_ids`
/// on the output are RE-DERIVED from the rewritten IRI bytes — not copied: a
/// term whose bytes a rewrite actually changed (e.g. the caller's own content
/// IRIs, if any) is re-recognized against its NEW bytes, which is the correct
/// semantics, not a stale copy. The derivation-predecessor index
/// (`predecessors`/`predecessor_chain`) needs no separate remapping at all: it
/// is not an independent stored table but a lazy decode of the (already
/// carried-forward, unchanged) annotation rows against the configured
/// derivation predicate, so once the predicate IRI is threaded through it
/// resolves on the output exactly as it did on `ds`. When `ds` never
/// configured content addressing, the output carries none either — no
/// fabricated scheme.
///
/// # Panics
/// Never on a mapper that keeps positional validity (the [`TermMapper::map_iri`]
/// `iri_only` contract): a positionally valid rewrite of a valid dataset
/// re-freezes without a diagnostic.
pub(crate) fn rebuild_dataset<M: TermMapper>(
    ds: &RdfDataset,
    mapper: &mut M,
) -> Result<RdfDataset, M::Error> {
    let builder = ds.rebuild_builder();
    rebuild_view(
        ds,
        builder,
        |handle| ds.location_of(handle).cloned(),
        mapper,
    )
    .map_err(|error| match error {
        ViewRebuildError::Mapper(error) => error,
        ViewRebuildError::Read(never) => match never {},
        // INVARIANT: a frozen dataset interns every datatype as an IRI.
        ViewRebuildError::ForeignId => {
            unreachable!("a literal datatype of a frozen dataset must be an IRI")
        }
    })
}

/// [`rebuild_dataset`] over any [`DatasetView`], into the caller-configured `builder`.
///
/// Quads, reifier bindings, annotations and named-graph declarations are read
/// through the view's own surfaces, so a composite or delta view is rewritten in
/// place with no materialized copy. `location` supplies the source location of the
/// quad at a frozen ordinal; a view that carries none passes `|_| None`. Content
/// addressing is whatever `builder` was configured with.
///
/// # Errors
/// The mapper's or builder's refusal, the view's first read failure (including a
/// latched failure of an iterator that stopped early), or
/// [`ViewRebuildError::ForeignId`].
pub(crate) fn rebuild_view<D: DatasetView, M: TermMapper<D::Id>>(
    view: &D,
    builder: RdfDatasetBuilder,
    location: impl Fn(QuadHandle) -> Option<crate::RdfLocation>,
    mapper: &mut M,
) -> Result<RdfDataset, ViewRebuildError<M::Error, D::ReadError>> {
    rebuild_rows(
        view,
        builder,
        RowSource {
            quads: view
                .quads()
                .enumerate()
                .map(|(index, q)| (q, location(QuadHandle::from_index(index as u32)))),
            // Each surface is opened only when its replay starts, as the
            // sequential loops did, so a view's per-surface work and read
            // failures keep their order.
            reifiers: std::iter::once(())
                .flat_map(|()| view.reifier_quads())
                .map(|q| (q.s, q.o, q.g)),
            annotations: std::iter::once(())
                .flat_map(|()| view.annotation_quads())
                .map(|q| (q.s, q.p, q.o, q.g)),
            graphs: std::iter::once(())
                .filter(|()| view.supports_named_graphs())
                .flat_map(|()| view.named_graphs()),
        },
        mapper,
    )
}

/// The statement rows [`rebuild_rows`] replays, each surface in frozen order.
pub(crate) struct RowSource<Q, R, A, G> {
    /// Quads with their source locations.
    pub(crate) quads: Q,
    /// `(reifier, triple term, graph)` bindings.
    pub(crate) reifiers: R,
    /// `(reifier, predicate, object, graph)` annotations.
    pub(crate) annotations: A,
    /// Declared named graphs; empty for a view without graph support.
    pub(crate) graphs: G,
}

/// The one replay [`rebuild_view`] and the consuming rebuilds share: `view`
/// resolves terms, `rows` supplies the statements. An owning `rows` may release
/// each row as it is replayed.
///
/// # Errors
/// As [`rebuild_view`].
pub(crate) fn rebuild_rows<D, M, Q, R, A, G>(
    view: &D,
    mut builder: RdfDatasetBuilder,
    rows: RowSource<Q, R, A, G>,
    mapper: &mut M,
) -> Result<RdfDataset, ViewRebuildError<M::Error, D::ReadError>>
where
    D: DatasetView,
    M: TermMapper<D::Id>,
    Q: Iterator<Item = (QuadIds<D::Id>, Option<crate::RdfLocation>)>,
    R: Iterator<Item = (D::Id, D::Id, Option<D::Id>)>,
    A: Iterator<Item = (D::Id, D::Id, D::Id, Option<D::Id>)>,
    G: Iterator<Item = D::Id>,
{
    for (q, loc) in rows.quads {
        let s = reintern(view, &mut builder, q.s, mapper, false)?;
        let p = reintern(view, &mut builder, q.p, mapper, true)?;
        let o = reintern(view, &mut builder, q.o, mapper, false)?;
        let g = match q.g {
            Some(g) => Some(reintern(view, &mut builder, g, mapper, false)?),
            None => None,
        };
        let handle = builder
            .push_quad_with_handle(s, p, o, g)
            .map_err(mapper_error)?;
        if let Some(loc) = loc {
            builder.attach_location(handle, loc);
        }
    }
    for (reifier, target, graph) in rows.reifiers {
        let r = reintern(view, &mut builder, reifier, mapper, false)?;
        let t = reintern(view, &mut builder, target, mapper, false)?;
        let g = match graph {
            Some(g) => Some(reintern(view, &mut builder, g, mapper, false)?),
            None => None,
        };
        builder
            .push_reifier_in_graph(r, t, g)
            .map_err(mapper_error)?;
    }
    mapper.record_reifier_predicate(&builder);
    for (reifier, predicate, object, graph) in rows.annotations {
        let r = reintern(view, &mut builder, reifier, mapper, false)?;
        let p = reintern(view, &mut builder, predicate, mapper, true)?;
        let o = reintern(view, &mut builder, object, mapper, false)?;
        let g = match graph {
            Some(g) => Some(reintern(view, &mut builder, g, mapper, false)?),
            None => None,
        };
        builder
            .push_annotation_in_graph(r, p, o, g)
            .map_err(mapper_error)?;
    }
    for g in rows.graphs {
        let g = reintern(view, &mut builder, g, mapper, false)?;
        builder.declare_named_graph(g).map_err(mapper_error)?;
    }
    if let Some(error) = view.read_error() {
        return Err(ViewRebuildError::Read(error));
    }
    match Arc::try_unwrap(builder.freeze().map_err(mapper_error)?) {
        Ok(dataset) => Ok(dataset),
        Err(arc) => arc.owned_snapshot().map_err(mapper_error),
    }
}

/// The [`skolemize`] mapper: every blank becomes a genid IRI; a pre-existing
/// IRI under the same genid space is refused (invertibility).
struct Skolemizer {
    /// `{authority}/.well-known/genid/`.
    prefix: String,
}

impl TermMapper for Skolemizer {
    type Error = SkolemError;

    fn map_blank(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        _id: TermId,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, SkolemError> {
        let iri = format!("{}{}", self.prefix, encode_blank(label, scope));
        Ok(builder.intern_iri(&iri)?)
    }

    fn map_iri(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        iri: &str,
        _iri_only: bool,
    ) -> Result<TermId, SkolemError> {
        if iri.starts_with(&self.prefix) {
            return Err(SkolemError::ReservedGenid { iri: iri.into() });
        }
        Ok(builder.intern_iri(iri)?)
    }
}

/// The [`deskolemize`] mapper: exactly the IRIs under the caller's genid space
/// decode back to blanks; everything else passes through unchanged.
struct Deskolemizer {
    /// `{authority}/.well-known/genid/`.
    prefix: String,
    /// The `(label, scope)` pairs the dataset already carries as blanks — a
    /// decode landing on one of these is a refused conflation.
    existing: BTreeSet<(Box<str>, BlankScope)>,
}

impl TermMapper for Deskolemizer {
    type Error = SkolemError;

    fn map_blank(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        _id: TermId,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, SkolemError> {
        Ok(builder.intern_blank(label, scope)?)
    }

    fn map_iri(
        &mut self,
        builder: &mut RdfDatasetBuilder,
        iri: &str,
        iri_only: bool,
    ) -> Result<TermId, SkolemError> {
        let Some(segment) = iri.strip_prefix(&self.prefix) else {
            // Not under OUR authority's genid space: untouched — including any
            // other authority's `/.well-known/genid/` IRIs.
            return Ok(builder.intern_iri(iri)?);
        };
        if iri_only {
            return Err(SkolemError::GenidInIriOnlyPosition { iri: iri.into() });
        }
        let (label, scope) =
            decode_blank(segment).map_err(|reason| SkolemError::MalformedGenid {
                iri: iri.into(),
                reason,
            })?;
        if self.existing.contains(&(label.as_str().into(), scope)) {
            return Err(SkolemError::BlankCollision {
                label: label.into_boxed_str(),
                scope,
            });
        }
        Ok(builder.intern_blank(&label, scope)?)
    }
}

/// Collect every `(label, scope)` blank the dataset carries in any statement
/// surface (quads, quoted triples, reifiers, annotations, graph declarations).
fn existing_blanks(ds: &RdfDataset) -> BTreeSet<(Box<str>, BlankScope)> {
    /// Collect the blanks of the term at `id`, through its triple-term nesting, over
    /// [`visit_nested`]'s work list.
    fn walk(ds: &RdfDataset, id: TermId, out: &mut BTreeSet<(Box<str>, BlankScope)>) {
        let ControlFlow::Continue(()) = visit_nested(id, |id| -> ControlFlow<Infallible, _> {
            ControlFlow::Continue(match ds.resolve(id) {
                TermRef::Blank { label, scope } => {
                    out.insert((label.into(), scope));
                    None
                }
                TermRef::Triple { s, p, o } => Some([s, p, o]),
                TermRef::Iri(_) | TermRef::Literal { .. } => None,
            })
        });
    }
    let mut out = BTreeSet::new();
    for q in ds.quads() {
        walk(ds, q.s, &mut out);
        walk(ds, q.o, &mut out);
        if let Some(g) = q.g {
            walk(ds, g, &mut out);
        }
    }
    for (r, t, g) in ds.reifiers_with_graph() {
        walk(ds, r, &mut out);
        walk(ds, t, &mut out);
        if let Some(g) = g {
            walk(ds, g, &mut out);
        }
    }
    for (r, _p, o, g) in ds.annotations_with_graph() {
        walk(ds, r, &mut out);
        walk(ds, o, &mut out);
        if let Some(g) = g {
            walk(ds, g, &mut out);
        }
    }
    for g in ds.named_graphs() {
        walk(ds, g, &mut out);
    }
    out
}

/// Skolemize `dataset` under the caller-supplied `authority`: return a NEW
/// frozen dataset in which every blank node — in subject, object, and
/// graph-name position, inside quoted-triple terms, as a reifier, in
/// annotations, and in named-graph declarations — is replaced by the IRI
/// `{authority}/.well-known/genid/{encoded}`, per the RDF 1.2 skolemization
/// scheme. `encoded` is the injective, reversible segment encoding of the
/// blank's `(label, scope)` documented at module level, so [`deskolemize`]
/// under the same authority reconstructs the original dataset exactly (labels
/// AND scopes). All other terms, quads, reifiers, annotations, and quad source
/// locations are preserved. The non-serialized derived side tables
/// (`content_ids`, `predecessors`/`predecessor_chain`) survive the rewrite too
/// (the crate-private `rebuild_dataset` helper implements the exact contract):
/// content addressing re-derives from the output's IRI bytes under `dataset`'s own
/// [`ContentIdScheme`](crate::ContentIdScheme), and the predecessor index
/// resolves over the carried-forward annotation table.
///
/// Deterministic: a pure function of `(dataset, authority)` — no RNG, no
/// clocks, no global state.
///
/// # Errors
/// [`SkolemError::InvalidAuthority`] if `authority` is empty, carries
/// whitespace/control or IRI-forbidden characters, carries a `#` or `?`, has
/// no scheme, or ends with `/`; [`SkolemError::ReservedGenid`] if the dataset
/// already carries an IRI under `{authority}/.well-known/genid/` (skolemizing
/// it would make the operation non-invertible).
pub fn skolemize(dataset: &RdfDataset, authority: &str) -> Result<RdfDataset, SkolemError> {
    let prefix = genid_prefix(authority)?;
    rebuild_dataset(dataset, &mut Skolemizer { prefix })
}

/// Deskolemize `dataset` under the caller-supplied `authority`: return a NEW
/// frozen dataset in which exactly the IRIs under
/// `{authority}/.well-known/genid/` are decoded back to the blank nodes
/// (`label`, `scope`) they encode, in every position blanks may occupy. IRIs
/// under any OTHER authority's genid path are untouched. The exact inverse of
/// [`skolemize`] under the same authority. As with [`skolemize`], the
/// non-serialized derived side tables (`content_ids`,
/// `predecessors`/`predecessor_chain`) survive the rewrite (see the
/// crate-private `rebuild_dataset` helper).
///
/// Deterministic: a pure function of `(dataset, authority)`.
///
/// # Errors
/// [`SkolemError::InvalidAuthority`] as for [`skolemize`];
/// [`SkolemError::MalformedGenid`] if a genid IRI under this authority does not
/// decode under the documented grammar (corrupt input is refused, never
/// silently passed through); [`SkolemError::GenidInIriOnlyPosition`] if such an
/// IRI sits in a predicate or datatype slot (a blank node is illegal there, so
/// no skolemization can have produced it); [`SkolemError::BlankCollision`] if a
/// decode lands on a `(label, scope)` the dataset already carries as a blank
/// (decoding would silently conflate two distinct nodes).
pub fn deskolemize(dataset: &RdfDataset, authority: &str) -> Result<RdfDataset, SkolemError> {
    let prefix = genid_prefix(authority)?;
    let existing = existing_blanks(dataset);
    rebuild_dataset(dataset, &mut Deskolemizer { prefix, existing })
}

impl thin_rust_error::StructuredError for SkolemError {
    thin_rust_error::error_visit! {
        Invalid(cause) => "skolem-invalid" { "cause" => Cause(cause) },
        Storage(cause) => "skolem-storage" { "cause" => Cause(cause) },
        InvalidAuthority { authority, reason } => "skolem-invalid-authority" {
            "authority" => Text(authority),
            "reason" => Code(reason),
        },
        ReservedGenid { iri } => "skolem-reserved-genid" { "iri" => Identifier(iri) },
        MalformedGenid { iri, reason } => "skolem-malformed-genid" {
            "iri" => Identifier(iri),
            "reason" => Code(reason),
        },
        GenidInIriOnlyPosition { iri } => "skolem-genid-in-iri-only-position" { "iri" => Identifier(iri) },
        BlankCollision { label, scope } => "skolem-blank-collision" {
            "label" => Text(label),
            "scope" => Unsigned(u128::from(scope.ordinal())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::canon::try_canonicalize;
    use crate::ir::{RdfDatasetBuilder, canonical_relabel};

    const AUTHORITY: &str = "https://example.org";
    const PREFIX: &str = "https://example.org/.well-known/genid/";

    /// A dataset exercising every blank surface with hostile labels: spaces,
    /// control bytes, unicode, non-default scopes, a blank graph name, blanks
    /// inside a quoted-triple term, a blank reifier, and an annotation.
    fn hostile_dataset() -> RdfDataset {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        let bad = b.intern_blank("bad label", BlankScope::DEFAULT).unwrap();
        let ctl = b
            .intern_blank("ctl\u{1}\u{7f}byte", BlankScope::DEFAULT)
            .unwrap();
        let uni = b.intern_blank("日本-λ", BlankScope(3)).unwrap();
        let bg = b.intern_blank("graph blank", BlankScope(2)).unwrap();
        b.push_quad(bad, p, ctl, None).unwrap();
        b.push_quad(uni, p, o, Some(bg)).unwrap();
        let qs = b
            .intern_blank("quoted subject", BlankScope::DEFAULT)
            .unwrap();
        let triple = b.intern_triple(qs, p, o).unwrap();
        b.push_quad(bad, p, triple, None).unwrap();
        let r = b.intern_blank("reifier blank", BlankScope(5)).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_annotation(r, p, ctl).unwrap();
        Arc::try_unwrap(b.freeze().expect("valid"))
            .unwrap_or_else(|arc| arc.owned_snapshot().unwrap())
    }

    /// Every blank `(label, scope)` reachable in `ds`'s statement surfaces.
    fn blank_set(ds: &RdfDataset) -> BTreeSet<(Box<str>, BlankScope)> {
        existing_blanks(ds)
    }

    // -------------------------------------------------------------------
    // skolemize ∘ deskolemize = identity
    // -------------------------------------------------------------------

    #[test]
    fn skolemize_then_deskolemize_is_the_identity_on_a_hostile_dataset() {
        let ds = hostile_dataset();
        let sk = skolemize(&ds, AUTHORITY).expect("skolemize");
        // No blanks remain anywhere, and every minted IRI is path-safe.
        assert!(
            blank_set(&sk).is_empty(),
            "skolemize must convert ALL blanks"
        );
        for i in 0..sk.term_count() {
            if let TermRef::Iri(iri) = sk
                .resolve(TermId::from_index(i as u32).expect("stored term index is representable"))
                && let Some(segment) = iri.strip_prefix(PREFIX)
            {
                assert!(
                    segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "genid segment must stay IRI-path-safe: {segment:?}"
                );
            }
        }
        let back = deskolemize(&sk, AUTHORITY).expect("deskolemize");
        assert_eq!(
            try_canonicalize(
                &back,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &ds,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            "round trip must preserve the dataset up to canonical bytes"
        );
        assert_eq!(
            blank_set(&back),
            blank_set(&ds),
            "round trip must reconstruct the exact (label, scope) pairs"
        );
    }

    #[test]
    fn skolemize_is_deterministic() {
        let ds = hostile_dataset();
        let a = skolemize(&ds, AUTHORITY).expect("skolemize");
        let b = skolemize(&ds, AUTHORITY).expect("skolemize");
        assert_eq!(
            try_canonicalize(
                &a,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &b,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
    }

    // -------------------------------------------------------------------
    // deskolemize scoping and refusals
    // -------------------------------------------------------------------

    #[test]
    fn deskolemize_leaves_foreign_genid_authorities_untouched() {
        let foreign = "https://other.example/.well-known/genid/s0-x";
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(foreign).unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        let out = deskolemize(&ds, AUTHORITY).expect("foreign genids are not ours to decode");
        let survived = (0..out.term_count())
            .any(|i| matches!(out.resolve(TermId::from_index(i as u32).expect("stored term index is representable")), TermRef::Iri(iri) if iri == foreign));
        assert!(
            survived,
            "the foreign genid IRI must pass through unchanged"
        );
        assert!(blank_set(&out).is_empty());
    }

    #[test]
    fn deskolemize_refuses_a_malformed_genid_under_our_authority() {
        for segment in [
            "s01-a",
            "x0-a",
            "s0",
            "s0--4",
            "s0--4A",
            "s0--41",
            "extra/segments",
        ] {
            let mut b = RdfDatasetBuilder::new();
            let s = b.intern_iri(&format!("{PREFIX}{segment}")).unwrap();
            let p = b.intern_iri("http://example.org/p").unwrap();
            let o = b.intern_iri("http://example.org/o").unwrap();
            b.push_quad(s, p, o, None).unwrap();
            let ds = b.freeze().expect("valid");
            assert!(
                matches!(
                    deskolemize(&ds, AUTHORITY),
                    Err(SkolemError::MalformedGenid { .. })
                ),
                "segment {segment:?} must be refused as corrupt"
            );
        }
    }

    #[test]
    fn deskolemize_refuses_a_genid_in_predicate_or_datatype_position() {
        // Predicate.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let genid_p = b.intern_iri(&format!("{PREFIX}s0-x")).unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, genid_p, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            deskolemize(&ds, AUTHORITY),
            Err(SkolemError::GenidInIriOnlyPosition { .. })
        ));

        // Literal datatype.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let lit = b
            .intern_literal(RdfLiteral::typed("5", format!("{PREFIX}s0-x")))
            .unwrap();
        b.push_quad(s, p, lit, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            deskolemize(&ds, AUTHORITY),
            Err(SkolemError::GenidInIriOnlyPosition { .. })
        ));
    }

    #[test]
    fn deskolemize_refuses_a_decode_that_collides_with_a_live_blank() {
        let mut b = RdfDatasetBuilder::new();
        let existing = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
        let genid = b.intern_iri(&format!("{PREFIX}s0-x")).unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        b.push_quad(existing, p, genid, None).unwrap();
        let ds = b.freeze().expect("valid");
        match deskolemize(&ds, AUTHORITY) {
            Err(SkolemError::BlankCollision { label, scope }) => {
                assert_eq!(&*label, "x");
                assert_eq!(scope, BlankScope::DEFAULT);
            }
            other => panic!("a conflating decode must be refused; got {other:?}"),
        }
    }

    #[test]
    fn skolemize_refuses_a_dataset_already_carrying_our_genid_space() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{PREFIX}s0-x")).unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_blank("b", BlankScope::DEFAULT).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            skolemize(&ds, AUTHORITY),
            Err(SkolemError::ReservedGenid { .. })
        ));
    }

    // -------------------------------------------------------------------
    // Authority validation
    // -------------------------------------------------------------------

    #[test]
    fn hostile_authorities_are_refused_by_both_operations() {
        let ds = hostile_dataset();
        for authority in [
            "",
            "   ",
            "no-scheme",
            "1http://x",
            "https://example.org/",
            "http://exa mple.org",
            "http://x<y>",
            "https://example.org#frag",
            "https://example.org?q=1",
        ] {
            assert!(
                matches!(
                    skolemize(&ds, authority),
                    Err(SkolemError::InvalidAuthority { .. })
                ),
                "skolemize must refuse authority {authority:?}"
            );
            assert!(
                matches!(
                    deskolemize(&ds, authority),
                    Err(SkolemError::InvalidAuthority { .. })
                ),
                "deskolemize must refuse authority {authority:?}"
            );
        }
    }

    // -------------------------------------------------------------------
    // The segment encoding itself
    // -------------------------------------------------------------------

    #[test]
    fn encoding_is_injective_on_a_hostile_pair_set() {
        let pairs: &[(&str, BlankScope)] = &[
            ("a", BlankScope::DEFAULT),
            ("a", BlankScope(1)),
            ("s1-a", BlankScope::DEFAULT),
            ("a-62", BlankScope::DEFAULT),
            ("ab", BlankScope::DEFAULT),
            ("bad label", BlankScope::DEFAULT),
            ("bad-label", BlankScope::DEFAULT),
            ("bad+label", BlankScope::DEFAULT),
            ("\u{1}", BlankScope::DEFAULT),
            ("日", BlankScope::DEFAULT),
            ("", BlankScope::DEFAULT),
            ("", BlankScope(1)),
            ("a", BlankScope(12)),
            ("a12", BlankScope::DEFAULT),
        ];
        let mut seen = std::collections::BTreeMap::new();
        for &(label, scope) in pairs {
            let encoded = encode_blank(label, scope);
            assert!(
                encoded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "encoding must stay in the path-safe alphabet: {encoded:?}"
            );
            if let Some(previous) = seen.insert(encoded.clone(), (label, scope)) {
                panic!(
                    "encoding {encoded:?} conflates {previous:?} with {:?}",
                    (label, scope)
                );
            }
        }
    }

    #[test]
    fn encoding_round_trips_through_decoding() {
        for (label, scope) in [
            ("bad label", BlankScope::DEFAULT),
            ("ctl\u{1}\u{7f}", BlankScope(7)),
            ("日本-λ", BlankScope(3)),
            ("", BlankScope::DEFAULT),
            ("plain0", BlankScope(u32::MAX)),
        ] {
            let encoded = encode_blank(label, scope);
            let decoded = decode_blank(&encoded).expect("every encoding decodes");
            assert_eq!(decoded, (label.to_owned(), scope), "via {encoded:?}");
        }
    }

    #[test]
    fn escape_label_bytes_golden_and_round_trip() {
        let mut out = String::new();
        escape_label_bytes_into("f_<http://ex.org/a b>\u{e9}-Z9".as_bytes(), &mut out);
        assert_eq!(out, "f-5f-3chttp-3a-2f-2fex-2eorg-2fa-20b-3e-c3-a9-2dZ9");
        let (decoded, scope) = decode_blank(&format!("s0-{out}")).expect("decodes");
        assert_eq!(decoded, "f_<http://ex.org/a b>\u{e9}-Z9");
        assert_eq!(scope, BlankScope::DEFAULT);
        let mut appended = String::from("keep");
        escape_label_bytes_into(b"", &mut appended);
        assert_eq!(appended, "keep");
    }

    #[test]
    fn decoding_rejects_everything_outside_the_canonical_image() {
        for bad in [
            "",
            "s",
            "s-",
            "s0",
            "s01-a",
            "s4294967296-a",
            "x0-a",
            "0-a",
            "s0-A-",
            "s0--4",
            "s0--4A",
            "s0--4g",
            "s0--41",
            "s0-a b",
            "s0--ff-ff",
        ] {
            assert!(decode_blank(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    // -------------------------------------------------------------------
    // The two recourses agree on what they preserve
    // -------------------------------------------------------------------

    #[test]
    fn coalescing_rewrite_keeps_locations_on_the_deduplicated_row() {
        struct CoalescingMapper;

        impl TermMapper for CoalescingMapper {
            type Error = SkolemError;

            fn map_blank(
                &mut self,
                builder: &mut RdfDatasetBuilder,
                _id: TermId,
                label: &str,
                scope: BlankScope,
            ) -> Result<TermId, Self::Error> {
                Ok(builder.intern_blank(label, scope).unwrap())
            }

            fn map_iri(
                &mut self,
                builder: &mut RdfDatasetBuilder,
                iri: &str,
                _iri_only: bool,
            ) -> Result<TermId, Self::Error> {
                let mapped = if iri == "http://example.org/second" {
                    "http://example.org/first"
                } else {
                    iri
                };
                Ok(builder.intern_iri(mapped).unwrap())
            }
        }

        let mut builder = RdfDatasetBuilder::new();
        let s = builder.intern_iri("http://example.org/s").unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let first = builder.intern_iri("http://example.org/first").unwrap();
        let second = builder.intern_iri("http://example.org/second").unwrap();
        let next = builder.intern_iri("http://example.org/next").unwrap();
        builder.push_quad(s, p, first, None).unwrap();
        let located = builder.push_quad_with_handle(s, p, second, None).unwrap();
        let location = crate::RdfLocation::file("source.ttl").with_line(7);
        builder.attach_location(located, location.clone());
        builder.push_quad(s, p, next, None).unwrap();
        let source = builder.freeze().expect("valid source");
        let rewritten = rebuild_dataset(&source, &mut CoalescingMapper).expect("valid rewrite");
        assert_eq!(rewritten.quad_count(), 2);
        let first = rewritten
            .term_id_by_iri("http://example.org/first")
            .expect("coalesced object");
        for (index, quad) in rewritten.quads().enumerate() {
            let handle = QuadHandle::from_index(u32::try_from(index).expect("index"));
            let expected = (quad.o == first).then_some(&location);
            assert_eq!(rewritten.location_of(handle), expected);
        }
    }

    #[test]
    fn the_rewrite_preserves_quad_source_locations() {
        let mut b = RdfDatasetBuilder::new();
        let handle = b.next_quad_handle().unwrap();
        let s = b.intern_blank("bad label", BlankScope::DEFAULT).unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let loc = crate::RdfLocation {
            path: Some("input.jsonld".to_owned()),
            line: Some(7),
            column: Some(3),
            ..Default::default()
        };
        b.attach_location(handle, loc.clone());
        let ds = b.freeze().expect("valid");
        let sk = skolemize(&ds, AUTHORITY).expect("skolemize");
        let back = deskolemize(&sk, AUTHORITY).expect("deskolemize");
        for out in [&sk, &back] {
            assert_eq!(
                out.location_of(QuadHandle::from_index(0)),
                Some(&loc),
                "the rewrite must carry the quad's source location"
            );
        }
    }

    #[test]
    fn skolemize_and_canonical_relabel_both_preserve_isomorphism_class() {
        let ds = hostile_dataset();
        let relabeled = canonical_relabel(
            &ds,
            &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None),
        )
        .expect("relabel");
        let round = deskolemize(&skolemize(&ds, AUTHORITY).expect("skolemize"), AUTHORITY)
            .expect("deskolemize");
        assert_eq!(
            try_canonicalize(
                &relabeled,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &ds,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
        assert_eq!(
            try_canonicalize(
                &round,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &ds,
                &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
    }

    /// Find the [`TermId`] of an interned IRI by linear scan. A rewrite mints a
    /// fresh term table, so a test that wants to assert on the OUTPUT's view of
    /// a particular IRI (rather than the source's `TermId`, which is only valid
    /// in the source) must look it up by value.
    fn find_iri(ds: &RdfDataset, iri: &str) -> TermId {
        (0..ds.term_count())
            .map(|i| TermId::from_index(i as u32).expect("stored term index is representable"))
            .find(|&id| matches!(ds.resolve(id), TermRef::Iri(found) if found == iri))
            .unwrap_or_else(|| panic!("IRI {iri:?} not found in the rewritten dataset"))
    }

    #[test]
    fn rewrites_carry_content_addressing_and_predecessors_forward() {
        // The true contract (see `rebuild_dataset`): the source's ContentIdScheme
        // and derivation predicate are threaded onto the rewrite's builder, so
        // content addressing RE-DERIVES over the output's (here: unchanged, since
        // only the blank node is rewritten) IRI bytes, and the predecessor index
        // — a lazy decode of the carried-forward annotation table — resolves on
        // the output exactly as it did on the source.
        let scheme = crate::content_id::ContentIdScheme::new("blake3:").expect("valid scheme");
        const DERIVED_FROM: &str = "http://example.org/derivedFrom";
        const SUCCESSOR_IRI: &str =
            "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const PREDECESSOR_IRI: &str =
            "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mut b =
            RdfDatasetBuilder::with_content_addressing(scheme.clone(), Some(DERIVED_FROM.into()));
        let successor = b.intern_iri(SUCCESSOR_IRI).unwrap();
        let predecessor = b.intern_iri(PREDECESSOR_IRI).unwrap();
        let derived_from = b.intern_iri(DERIVED_FROM).unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b
            .intern_blank("hostile label", BlankScope::DEFAULT)
            .unwrap();
        b.push_quad(successor, p, o, None).unwrap();
        b.push_annotation(successor, derived_from, predecessor)
            .unwrap();
        let ds = b.freeze().expect("freeze");

        assert_eq!(
            ds.content_ids().count(),
            2,
            "source recognizes both content IRIs"
        );
        assert_eq!(
            ds.predecessors(successor),
            &[predecessor],
            "source resolves the configured derivation predicate"
        );

        let sk = skolemize(&ds, AUTHORITY).expect("skolemize");
        let desk = deskolemize(&sk, AUTHORITY).expect("deskolemize");
        let relabeled = canonical_relabel(
            &ds,
            &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None),
        )
        .expect("relabel");
        for (name, out) in [
            ("skolemize", &sk),
            ("deskolemize", &desk),
            ("canonical_relabel", &relabeled),
        ] {
            assert_eq!(
                out.content_id_scheme(),
                Some(&scheme),
                "{name}: the ContentIdScheme survives the rewrite"
            );
            assert_eq!(
                out.content_ids().count(),
                2,
                "{name}: content addressing re-derives over the rewritten output"
            );
            let out_successor = find_iri(out, SUCCESSOR_IRI);
            let out_predecessor = find_iri(out, PREDECESSOR_IRI);
            assert_eq!(
                out.predecessors(out_successor),
                &[out_predecessor],
                "{name}: the predecessor index resolves on the rewritten output"
            );
        }
    }

    #[test]
    fn rewrites_of_a_dataset_without_content_addressing_fabricate_nothing() {
        // The other half of the contract: a source that never configured content
        // addressing must not have one conjured for it — the output's scheme and
        // content-id table stay exactly as absent/empty as the source's.
        let ds = hostile_dataset();
        assert_eq!(
            ds.content_id_scheme(),
            None,
            "source never configured a scheme"
        );
        assert_eq!(ds.content_ids().count(), 0);

        let sk = skolemize(&ds, AUTHORITY).expect("skolemize");
        let relabeled = canonical_relabel(
            &ds,
            &mut crate::CanonicalizationControl::new(crate::CANON_CORPUS_POLICY, None),
        )
        .expect("relabel");
        for (name, out) in [("skolemize", &sk), ("canonical_relabel", &relabeled)] {
            assert!(
                out.content_id_scheme().is_none(),
                "{name}: no scheme to fabricate"
            );
            assert_eq!(
                out.content_ids().count(),
                0,
                "{name}: no content ids to fabricate"
            );
        }
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The term rewrite and the blank survey against their recursive references.

    use std::collections::BTreeSet;

    use super::{
        BlankScope, RdfDataset, RdfDatasetBuilder, RdfLiteral, SkolemError, TermId, TermMapper,
        TermRef, existing_blanks, reintern, remap_composite_lexical,
    };
    use crate::backend::TermFactory as _;
    use crate::term_fixture::TermShape;

    /// A mapper that interns every term unchanged and logs every call it receives.
    #[derive(Default)]
    struct Logging(Vec<String>);

    impl TermMapper for Logging {
        type Error = SkolemError;

        fn map_blank(
            &mut self,
            builder: &mut RdfDatasetBuilder,
            id: TermId,
            label: &str,
            scope: BlankScope,
        ) -> Result<TermId, Self::Error> {
            self.0.push(format!("blank {id:?} {label} {scope:?}"));
            Ok(builder.intern_blank(label, scope).unwrap())
        }

        fn map_iri(
            &mut self,
            builder: &mut RdfDatasetBuilder,
            iri: &str,
            iri_only: bool,
        ) -> Result<TermId, Self::Error> {
            self.0.push(format!("iri {iri} {iri_only}"));
            Ok(builder.intern_iri(iri).unwrap())
        }

        fn record_term(&mut self, source: TermId, target: TermId) {
            self.0.push(format!("record {source:?} {target:?}"));
        }
    }

    fn reference_reintern(
        ds: &RdfDataset,
        builder: &mut RdfDatasetBuilder,
        id: TermId,
        mapper: &mut Logging,
        iri_only: bool,
    ) -> Result<TermId, SkolemError> {
        let mapped = match ds.resolve(id) {
            TermRef::Iri(iri) => mapper.map_iri(builder, iri, iri_only),
            TermRef::Blank { label, scope } => mapper.map_blank(builder, id, label, scope),
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let TermRef::Iri(dt) = ds.resolve(datatype) else {
                    unreachable!("a literal datatype is an IRI")
                };
                let mapped_datatype = mapper.map_iri(builder, dt, true)?;
                mapper.record_term(datatype, mapped_datatype);
                let lexical_form = match remap_composite_lexical(ds, builder, lexical, dt, mapper) {
                    Ok(text) => text,
                    Err(super::ViewRebuildError::Mapper(error)) => return Err(error),
                    Err(_) => unreachable!("a frozen dataset reads without failure"),
                };
                Ok(builder
                    .intern_literal(RdfLiteral {
                        lexical_form,
                        datatype: Some(dt.to_owned()),
                        language: language.map(str::to_owned),
                        direction,
                    })
                    .unwrap())
            }
            TermRef::Triple { s, p, o } => {
                let s = reference_reintern(ds, builder, s, mapper, false)?;
                let p = reference_reintern(ds, builder, p, mapper, true)?;
                let o = reference_reintern(ds, builder, o, mapper, false)?;
                Ok(builder.intern_triple(s, p, o).unwrap())
            }
        }?;
        mapper.record_term(id, mapped);
        Ok(mapped)
    }

    fn reference_blanks(ds: &RdfDataset, id: TermId, out: &mut BTreeSet<(Box<str>, BlankScope)>) {
        match ds.resolve(id) {
            TermRef::Blank { label, scope } => {
                out.insert((label.into(), scope));
            }
            TermRef::Triple { s, p, o } => {
                reference_blanks(ds, s, out);
                reference_blanks(ds, p, out);
                reference_blanks(ds, o, out);
            }
            TermRef::Iri(_) | TermRef::Literal { .. } => {}
        }
    }

    /// Every generated stored term is rewritten with the same calls, in the same order,
    /// to the same id as the recursive reference; and its blanks are surveyed as the
    /// reference surveys them.
    #[test]
    fn the_rewrite_and_the_survey_agree_with_their_recursive_references() {
        for seed in 0..300_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = crate::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                TermShape::WellFormed,
            );
            let mut builder = RdfDatasetBuilder::new();
            let object = builder.intern_value(&value).unwrap();
            let holder = builder.intern_iri("http://example.org/holder").unwrap();
            builder.push_quad(holder, holder, object, None).unwrap();
            let ds = builder.freeze().expect("a generated term freezes");
            let quad = ds.quads().next().expect("one quad");
            let object = quad.o;
            let (mut found, mut expected) = (Logging::default(), Logging::default());
            let (mut into, mut expected_into) =
                (RdfDatasetBuilder::new(), RdfDatasetBuilder::new());
            let id = reintern(&ds, &mut into, object, &mut found, false).unwrap();
            let reference =
                reference_reintern(&ds, &mut expected_into, object, &mut expected, false).unwrap();
            assert_eq!(id, reference, "seed {seed}");
            assert_eq!(found.0, expected.0, "seed {seed}");
            let mut blanks = BTreeSet::new();
            for id in [quad.s, quad.o] {
                reference_blanks(&ds, id, &mut blanks);
            }
            assert_eq!(existing_blanks(&ds), blanks, "seed {seed}");
        }
    }
}
