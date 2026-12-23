// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native **full W3C RDFC-1.0** RDF Dataset Canonicalization.
//!
//! This module is the canonicalization authority for the purrdf family. It
//! supersedes the simplified FNV signature comparator that `compare.rs` used to
//! carry: it implements the real algorithm — *Hash First Degree Quads* (§4.6),
//! initial canonical assignment (§4.4), and *Hash N-Degree Quads* (§4.8) with
//! *Hash Related Blank Node* (§4.7) and **permutation backtracking** — so it
//! resolves blank-node automorphisms instead of conceding a false negative.
//!
//! ## What it produces
//!
//! [`try_canonicalize`] assigns every blank node a **stable canonical label**
//! (`c14n0`, `c14n1`, …) purely from graph structure and emits the **canonical
//! N-Quads** form (lines bytewise-sorted, deduplicated). Two datasets are
//! RDF-isomorphic **iff** their canonical N-Quads strings are byte-equal — an
//! exact oracle (no false positives *and* no false negatives), which is what
//! [`super::compare::datasets_isomorphic`] is rebuilt on.
//!
//! ## The working seam is VIEW-generic
//!
//! Nothing in the algorithm needs a materialized [`RdfDataset`]: it reads quads,
//! the RDF 1.2 side tables and the term table, all of which
//! [`DatasetView`] already offers. So the whole seam —
//! component collection, the blank sweep, the admissibility sweep, the first- and
//! n-degree hashes and the canonical writer — is generic over `D: DatasetView` and
//! keyed on `D::Id`, and the view entry points ([`try_canonicalize_view`],
//! [`check_admissible_view`], [`blank_count_view`],
//! [`try_canonicalize_graph_view`]) run it directly on a composite or delta view with
//! **no intermediate dataset built anywhere**.
//!
//! The `&RdfDataset` entry points ([`try_canonicalize`], [`try_canonicalize_with`],
//! [`check_admissible`],
//! [`blank_count`]) are thin wrappers over that same core — `RdfDataset` IS a
//! `DatasetView`, so they are the `D = RdfDataset` instantiation and their output is
//! byte-identical to what it was before the seam existed, not merely equivalent.
//!
//! Identity is therefore comparable ACROSS view kinds: a composite view and the flat
//! dataset holding the same content canonicalize to the same bytes, so
//! [`super::compare::datasets_isomorphic`] compares them without materializing
//! either.
//!
//! ## SUBSUME + EXTEND: the RDF-1.2 overlay
//!
//! RDFC-1.0 is specified over triples/quads. purrdf's IR additionally carries a
//! **reifier** overlay (`reifier → triple-term` bindings) and an **annotation**
//! overlay (`reifier, predicate, object`), plus quoted **triple terms**. This
//! implementation folds all three into both the hashing and the canonical output
//! by normalizing every statement into a quad shape, using sentinel IRIs drawn
//! from the reserved [`RESERVED_NAMESPACE`]:
//!
//! - reifier `(r, t)` → `r <urn:purrdf:rdfc:reifies> t .` (`t` is the triple term)
//! - annotation `(r, p, o)` → `r p o <urn:purrdf:rdfc:annotation> .`
//!
//! Because the sentinels are disjoint from genuine quads, the **reifier COUNT**
//! and **annotation presence** stay observable in the canonical form — preserving
//! the lossless identity contract (two datasets differing only in reifier
//! count or an annotation compare UNEQUAL). RDFC-1.0 canonicalizes blank labels
//! **only**: literal lexical forms, datatypes, language tags and base directions
//! are emitted verbatim (`0.70` ≠ `0.7`, `@en--ltr` ≠ `@en--rtl`).
//!
//! ### The sentinels are reserved by REFUSAL, not by assertion
//!
//! Disjointness is what makes the overlay lossless, and nothing about the IRI
//! syntax delivers it: `urn:purrdf:rdfc:reifies` is a perfectly legal IRI that a
//! dataset may assert as an ordinary predicate. Were such a dataset canonicalized,
//! a genuine reifier structure and a literal assertion of its lowered form would
//! produce the SAME canonical bytes — and for a content-addressed consumer that
//! mints identity from those bytes, two structurally different datasets sharing a
//! digest is an identity-forgery primitive, not a curiosity.
//!
//! So the disjointness is enforced rather than assumed: a dataset carrying ANY IRI
//! in [`RESERVED_NAMESPACE`], in any position, is REFUSED — see
//! [`ReservedVocabulary`] — except in the one shape this module itself emits, which
//! is folded back (next section). Refusal is chosen over injective escaping because
//! the property a consumer has to audit ("these bytes cannot be forged") is then a
//! single total rule over the input rather than a proof about an escaping function.
//!
//! ### …except the canonicalizer's OWN output, which is FOLDED back
//!
//! The refusal is a rule about an input dataset, and the canonical document is an
//! input: parse the N-Quads this module emits and the statement layer comes back as
//! plain quads bearing the sentinels, because that is precisely what the lowering
//! wrote. Read literally, the rule therefore refuses the canonicalizer's own output —
//! `canon(canon(g))` would not merely differ, it would not complete — and an identity
//! that cannot be re-derived from the bytes it was minted from is not an identity a
//! consumer can check.
//!
//! So a quad in EXACTLY the shape the lowering emits is FOLDED back into the
//! statement layer at ingestion instead of being refused:
//!
//! - `r <urn:purrdf:rdfc:reifies> t [g] .`, with `r` an IRI or blank node and `t` a
//!   triple term, is read as the reifier binding `(r, t, g)`.
//! - `r p o <urn:purrdf:rdfc:annotation> .`, with `r` an IRI or blank node and `p` an
//!   IRI, is read as the default-graph annotation `(r, p, o)`.
//!
//! Nothing else moves. A sentinel predicate over a non-triple object, a sentinel in
//! subject, object or datatype position, the annotation sentinel anywhere but a lone
//! graph slot, and every other IRI in the namespace are refused exactly as before —
//! and the fold smuggles nothing past the sweep, because the folded row's remaining
//! slots are swept like any other (a reserved IRI nested inside the triple term still
//! refuses).
//!
//! The fold is not a hole in the anti-forgery argument, it is that argument applied
//! in the other direction. The refusal exists because two datasets with DIFFERENT
//! content must not share canonical bytes; a quad in the exact emitted shape has the
//! SAME content as the reifier or annotation row it spells — it is that row, written
//! down — so giving the two one digest is the lossless overlay working as specified.
//! The fold is total and shape-exact in both directions, so it is injective on
//! content: every folded quad denotes exactly one statement-layer row, every row is
//! spelled by exactly one quad shape, and a dataset that carries a row BOTH ways
//! carries it once (the duplicate spelling is dropped, not counted twice).
//!
//! One shape is out of reach, and it is the emitter's doing rather than the fold's: a
//! NAMED-graph annotation lowers to a five-token line (`r p o <…:annotation> <g> .`)
//! which is not an N-Quads quad at all, so no quad can carry it and none is folded.
//! The graph-scoped entry point ([`try_canonicalize_graph_view`]) erases the graph slot,
//! so its output is always quad-shaped and folds in full.
//!
//! ## Termination (poison guard)
//!
//! The n-degree search is NP-hard in the worst case (pathologically symmetric
//! blank graphs). The caller explicitly selects finite or unlimited search through [`CanonicalizationControl`]. Exhaustion is
//! returned as [`CanonError::BudgetExceeded`]; no partial identity is published.
//!
//! ## This is NOT RDFC-1.0
//!
//! The overlay means a dataset carrying reifiers or annotations canonicalizes to
//! bytes an RDFC-1.0 implementation would not produce, and the refusal rule means
//! this implementation rejects inputs RDFC-1.0 accepts. On the RDF 1.1 subset —
//! no reifiers, no annotations, no triple terms, no reserved IRIs — the two agree
//! byte for byte, which is what the vendored W3C `rdf-canon` suite gates.
//!
//! Everything beyond that subset belongs to a NAMED, VERSIONED profile so a
//! consumer can pin it: see [`CANON_PROFILE_ID`] / [`CANON_PROFILE_VERSION`], and
//! `docs/RDF12-CANON-PROFILE.md` for the normative specification. A digest taken
//! over this output must never be labelled "RDFC-1.0".

use std::borrow::Cow;
use std::cmp::Ordering;
use std::convert::Infallible;

pub mod attestation;
mod state;
pub use state::{DatasetStateDigest, DatasetStateError};
mod ownership;
mod refusal;
pub use refusal::ReservedVocabulary;
mod terms;
pub use terms::screen_comparison_terms_with_memory;
mod result;
pub use result::Canonicalized;
mod order;
impl<E, Ev> purrdf_hash::error::StructuredError for ViewCanonError<E, Ev>
where
    E: purrdf_hash::error::StructuredError,
    Ev: purrdf_hash::error::StructuredError,
{
    purrdf_hash::error_visit! {
        NotReady { checkpoint, error, evidence } => "view-canon-not-ready" {
            "checkpoint" => Record(checkpoint),
            "error" => Cause(error),
            "evidence" => Record(evidence),
        },
        Refused(cause) => "view-canon-refused" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod order_tests;
mod output;
mod prepared;
pub use prepared::{
    CanonFamily, CanonRequest, PreparedCanon, PreparedCanonError, PreparedRefusal,
    prepare_canon_view, try_blake3_prepared_view, try_canonicalize_prepared_view,
    try_digest_prepared_view, try_lines_digest_prepared_view,
};
mod rendering;

use purrdf_lex::allocation::{Admission, Memory};
use purrdf_lex::walk::WorkList;
mod consuming;
mod control;
pub use consuming::canonical_relabel_consuming;
pub mod labelled;
mod memo;
mod related;
mod search_state;
pub use control::{
    CanonOutput, CanonPhase, CanonSelection, CanonicalizationControl, SearchConfiguration,
    SearchEvent, SearchPolicy, SearchPosition, SearchReceipt, SearchRefusal, SearchWork,
};
use control::{SearchRequest, SearchRun};
use purrdf_hash::sha2::{Sha256, Sha384};

use super::dataset::QuadHandle;
use super::dataset::{QuadIds, RdfDataset, TermRef};
use super::skolem::TermMapper;
use super::term::{BlankScope, TermId, TermValue};
use super::term_walk::try_fold_term_with_memory;
use crate::content_store::ContentDigest;
use crate::dataset_view::{
    DatasetView, DrainCheckpoint, DrainFailure, FallibleDatasetView, GraphMatch, TermGuard,
    ViewTermId, checkpointed_drain,
};
use crate::hash::{FastMap, reserve_map_with_retained_memory};
use purrdf_lex::term_syntax::{
    TRIPLE_TERM_CLOSE, TRIPLE_TERM_OPEN, write_blank, write_iri_rdfc12_v3, write_literal_rdfc12_v3,
};
use related::{RelatedGroups, RelationScratch};
use search_state::{Charge, NDegreeCandidate, Permutations, RunningHash, Spare};

/// The IRI namespace the RDF 1.2 overlay lowers into, reserved by this profile.
///
/// **No term of an input dataset may be an IRI in this namespace, in any position,
/// except where it spells one of the overlay's own lowered rows.** A dataset that
/// carries one anywhere else is refused with [`ReservedVocabulary`]; see
/// [`CANON_PROFILE_ID`] for why refusal rather than convention is the contract, and
/// the module documentation for the two folded shapes and why folding them is the
/// anti-forgery argument rather than an exception to it.
///
/// The rule is stated over the NAMESPACE rather than over the two sentinel spellings
/// below, and that is the load-bearing choice. An enumeration would have to be
/// re-audited every time the overlay grows a row, and the audit is exactly the step
/// that gets skipped; a namespace rule is a single sentence a reader can check against
/// the whole module. It also costs nothing to widen: no vocabulary is published here,
/// so nothing legitimate is being excluded.
pub const RESERVED_NAMESPACE: &str = "urn:purrdf:rdfc:";

/// Sentinel predicate for a reifier binding in the canonical form (§ overlay).
const SENTINEL_REIFIES: &str = "urn:purrdf:rdfc:reifies";
/// Sentinel graph for an annotation row in the canonical form (§ overlay).
const SENTINEL_ANNOTATION_GRAPH: &str = "urn:purrdf:rdfc:annotation";
/// `rdf:reifies` — the REAL predicate a reifier binding denotes once lowered to the
/// [`CanonPresentation::FlatAssertion`] shape. A base quad that spells a reifier row
/// via [`SENTINEL_REIFIES`] carries the SENTINEL id in its predicate slot, not this
/// one, and a view holding the reifier ONLY that way may never have interned this
/// IRI at all — so it is rendered as literal text ([`Component::FlatReifier`]) rather
/// than resolved through an interned [`TermId`], the same mechanism
/// [`SENTINEL_REIFIES`] itself already uses for the overlay shape.
use purrdf_iri::vocab::rdf::REIFIES as RDF_REIFIES;
/// The canonical blank-label prefix (`c14n0`, `c14n1`, …) mandated by RDFC-1.0.
const CANON_PREFIX: &str = "c14n";
/// The temporary-issuer prefix used inside the n-degree search (RDFC-1.0 §4.5/4.8).
const TEMP_PREFIX: &str = "b";
/// The historical version-two finite ceiling, retained as an explicit opt-in value.
/// No entry point applies it automatically; callers may select
/// `RDFC_V2_CORPUS_POLICY`, including for the frozen corpus.
pub const RDFC_V2_CORPUS_POLICY: SearchPolicy = SearchPolicy::Finite(1_000_000);

/// The identifier of the canonicalization profile this module implements.
///
/// A consumer that mints identity from canonical bytes must be able to pin WHAT
/// produced them. Pinning a revision ("whatever `canon.rs` did at rev Z") does not
/// survive a refactor and says nothing about which behaviours are load-bearing, so
/// the algorithm — RDFC-1.0 base, the RDF 1.2 overlay lowering, the reserved
/// vocabulary, the refusal rule, the bounds — is specified under this stable name
/// in `docs/RDF12-CANON-PROFILE.md` and versioned by [`CANON_PROFILE_VERSION`].
///
/// This is an IDENTIFIER, not a vocabulary term: it is a bare token rather than an
/// IRI precisely so that nothing can dereference it, assert with it, or mistake it
/// for an ontology PurRDF does not publish.
pub const CANON_PROFILE_ID: &str = "purrdf-rdfc12";

/// The content-addressed identity of this profile's normative vector corpus.
///
/// The SHA-256 of the corpus's freeze manifest
/// (`scripts/conformance-frozen/vectors-rdf12-canon.sha256`), which in turn covers
/// every payload byte under `vectors/rdf12-canon/`. Defining it over the manifest
/// rather than over a bespoke traversal means a consumer can reproduce it with one
/// `sha256sum` and without running any of this crate's code — a digest only its
/// author can compute is not one anybody can independently check.
///
/// A consumer pins [`CANON_PROFILE_ID`], [`CANON_PROFILE_VERSION`] and this value
/// together: the first two say which algorithm was agreed, and this says which
/// evidence was agreed to demonstrate it.
pub const CANON_CORPUS_DIGEST: &str =
    "b9f367a47ebbf389f76efddb083040dae77b1987f96709bebb8af9fdb5818d3d";

/// The version of [`CANON_PROFILE_ID`] this build implements.
///
/// Incremented by any change to the canonical bytes a given dataset produces, to
/// the reserved vocabulary, to the refusal rule, or to the bounds — i.e. by any
/// change that could move a consumer's minted identity. A change that cannot move
/// output (a refactor, a faster search, a clearer diagnostic) does NOT increment
/// it, which is what makes the number worth pinning.
///
/// **v1 → v2**: the refusal rule narrowed. The two quad shapes this module's own
/// lowering emits — `r <urn:purrdf:rdfc:reifies> t [g] .` over a triple term, and
/// `r p o <urn:purrdf:rdfc:annotation> .` over an IRI predicate — are FOLDED back
/// into the statement layer instead of refused, which is what makes canonicalization
/// idempotent over its own output. Every other use of [`RESERVED_NAMESPACE`] refuses
/// exactly as in v1, and no input that v1 admitted changed bytes; the increment is
/// owed because two inputs v1 refused now canonicalize, and a refusal is part of the
/// contract a consumer pinned.
///
/// **v2 → v3**: caller-selected finite or unlimited search replaces the fixed
/// ceiling. Typed execution receipts bind the effective configuration and actual
/// charged events; successful canonical bytes are unchanged.
///
/// Version 3 writes U+FFFE and U+FFFF in a literal raw
/// ([`write_literal_rdfc12_v3`]), although the canonical form of RDF 1.2 N-Quads
/// (section 3) writes them as `UCHAR`: the digests this profile recorded were
/// taken over the raw bytes, and recomputing them is what the profile is kept
/// for. It likewise writes DEL and the C1 controls in an IRI escaped
/// ([`write_iri_rdfc12_v3`]), where the canonical form writes them raw. The
/// default canonical document follows section 3.
pub const CANON_PROFILE_VERSION: u32 = 3;

/// The identifier of the RDFC-1.0 overlay presentation: the RDF 1.2 statement layer
/// (reifiers, annotations) rendered through this profile's reserved sentinel IRIs
/// ([`RESERVED_NAMESPACE`]) — see [`CanonPresentation::Overlay`] for the exact shape.
/// Every entry point in this module named WITHOUT a `flat` infix ([`try_canonicalize`],
/// [`try_canonicalize_view`], [`try_canonicalize_graph_view`], …) pins this presentation;
/// it is the only presentation this module offered before
/// [`CANON_PRESENTATION_FLAT_ASSERTION_ID`] existed.
///
/// A consumer minting identity from this module's output pins FOUR coordinates
/// together: [`CANON_PROFILE_ID`] and [`CANON_PROFILE_VERSION`] say which algorithm
/// and which admissibility rule were agreed, this identifier (paired with
/// [`CANON_PRESENTATION_OVERLAY_VERSION`]) says which SHAPE the statement layer takes
/// in the output, and [`CanonHash`] is the last free choice. Like
/// [`CANON_PROFILE_ID`], this is a bare token rather than an IRI, so nothing can
/// dereference it or mistake it for vocabulary PurRDF does not publish.
pub const CANON_PRESENTATION_OVERLAY_ID: &str = "overlay";

/// The version of [`CANON_PRESENTATION_OVERLAY_ID`] this build implements.
///
/// Incremented by any change to the bytes the overlay presentation produces for a
/// given admitted view — never by a change that only affects
/// [`CANON_PRESENTATION_FLAT_ASSERTION_ID`]'s output, which versions independently.
/// What is ADMITTED (the reserved vocabulary and the refusal rule) is shared between
/// the two presentations and versioned once, by [`CANON_PROFILE_VERSION`].
pub const CANON_PRESENTATION_OVERLAY_VERSION: u32 = 1;

/// The identifier of the flat assertion presentation: the RDF 1.2 statement layer
/// lowered to ORDINARY quads carrying each row's own real predicate (`rdf:reifies`
/// for a reifier binding, the annotation's own predicate for an annotation row) —
/// no sentinel is ever minted. This holds for a row held NATIVELY (the side tables)
/// exactly as for a row a base quad merely SPELLS in the overlay's own sentinel
/// shape: the fold that reads a sentinel-spelled base quad back as a statement-layer
/// row (module documentation, "…except the canonicalizer's OWN output") runs before
/// presentation is applied, so a sentinel-spelled base quad lowers to the same
/// ordinary quad its natively-held twin does, under this presentation, just as it
/// renders through the sentinel under [`CanonPresentation::Overlay`] — the two
/// spellings of one row co-canonicalize under EITHER presentation, never only one.
/// See [`CanonPresentation::FlatAssertion`] for the exact shape and the id-level
/// dedup law, and `docs/RDF12-CANON-PROFILE.md` §3.3 for the normative
/// specification. [`try_canonicalize_flat_view`] and its `_flat_` siblings pin this
/// presentation.
///
/// Paired with [`CANON_PRESENTATION_FLAT_ASSERTION_VERSION`] as the third pinned
/// coordinate alongside [`CANON_PROFILE_ID`]/[`CANON_PROFILE_VERSION`] — see
/// [`CANON_PRESENTATION_OVERLAY_ID`] for the shared rationale.
pub const CANON_PRESENTATION_FLAT_ASSERTION_ID: &str = "flat-assertion";

/// The version of [`CANON_PRESENTATION_FLAT_ASSERTION_ID`] this build implements.
///
/// Incremented by any change to the bytes the flat presentation produces for a given
/// admitted view — never by a change that only affects
/// [`CANON_PRESENTATION_OVERLAY_ID`]'s output, which versions independently. What is
/// ADMITTED is shared between the two presentations and versioned once, by
/// [`CANON_PROFILE_VERSION`]: a dataset the profile refuses is refused under either
/// presentation, so this version cannot move by itself.
pub const CANON_PRESENTATION_FLAT_ASSERTION_VERSION: u32 = 1;

/// The RDFC-1.0 hash algorithm. SHA-256 is the default; SHA-384 is the spec's
/// alternative (RDFC-1.0 §3, exercised by W3C suite `test075`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanonHash {
    /// SHA-256 (the RDFC-1.0 default).
    Sha256,
    /// SHA-384.
    Sha384,
}

/// A digest rendered as fixed-capacity lowercase ASCII hex (`Copy`, so it sorts and
/// keys a `BTreeMap` without heap allocation). Holds SHA-256 (64 hex chars) or
/// SHA-384 (96 hex chars); within one canonicalization every hash shares an
/// algorithm, hence a length.
#[derive(Clone, Copy)]
struct HashHex {
    buf: [u8; 96],
    len: u8,
}

impl HashHex {
    /// The hex digits as `&str` (always valid ASCII hex by construction).
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: bytes `[0, len)` are ASCII hex digits written by `hex_of`.
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len as usize]) }
    }
}

impl PartialEq for HashHex {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for HashHex {}
impl PartialOrd for HashHex {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HashHex {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

/// Lowercase-hex a raw digest (32 bytes for SHA-256, 48 for SHA-384) into a [`HashHex`].
fn hex_of(digest: &[u8]) -> HashHex {
    let mut buf = [0u8; 96];
    // INVARIANT: callers pass a SHA-256 or SHA-384 digest of 32 or 48 bytes, whose
    // 64 or 96 digits fit `buf`; the digest types fix those lengths.
    let len = purrdf_hash::hex::encode_to_slice(digest, &mut buf)
        .expect("a SHA-256 or SHA-384 digest renders in 96 digits")
        .len();
    HashHex {
        buf,
        len: len as u8,
    }
}

/// Hash `bytes` under the selected algorithm, returning its lowercase hex.
fn digest_hex(hash: CanonHash, bytes: &[u8]) -> HashHex {
    match hash {
        CanonHash::Sha256 => hex_of(&Sha256::digest(bytes)),
        CanonHash::Sha384 => hex_of(&Sha384::digest(bytes)),
    }
}

/// Hash a sequence of already-serialized lines under the selected algorithm, feeding
/// each line into one running digest (Hash First Degree Quads, §4.6).
fn hash_lines<'a>(
    hash: CanonHash,
    lines: impl Iterator<Item = &'a str>,
    stop: Option<&dyn crate::StopSignal>,
) -> Result<HashHex, CanonError> {
    let result = match hash {
        CanonHash::Sha256 => {
            let mut h = Sha256::new();
            for line in lines {
                check_stop(stop)?;
                h.update(line.as_bytes());
            }
            hex_of(&h.finalize())
        }
        CanonHash::Sha384 => {
            let mut h = Sha384::new();
            for line in lines {
                check_stop(stop)?;
                h.update(line.as_bytes());
            }
            hex_of(&h.finalize())
        }
    };
    check_stop(stop)?;
    Ok(result)
}

fn record_first_degree_batch<Id: Copy>(
    batch: &mut purrdf_hash::sha2::Sha256Batch,
    ids: &[Option<Id>],
    record: &mut impl FnMut(Id, HashHex),
) {
    let (digests, count) = batch.finish_reset();
    for (id, digest) in ids[..count].iter().copied().zip(digests) {
        // INVARIANT: `ids[pending] = Some(b)` precedes each accepted `batch.push`,
        // so the first `count` slots of `ids` are all `Some`.
        record(
            id.expect("every accepted digest has a blank"),
            hex_of(&digest),
        );
    }
}

/// Canonicalize `ds` under profile [`CANON_PROFILE_ID`], returning a typed
/// [`CanonError`] on refusal.
///
/// **This is the entry point for UNTRUSTED input** — an independent
/// certificate-verification path folding caller-supplied bytes, or any consumer
/// minting identity from the result. Both refusals fail closed with a value the
/// caller can propagate: a pathologically symmetric blank graph never aborts the
/// process, and a dataset carrying the profile's reserved vocabulary is refused
/// rather than canonicalized into bytes another dataset could forge.
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] if any term is an IRI in
/// [`RESERVED_NAMESPACE`]; [`CanonError::BudgetExceeded`] if the n-degree search's
/// caller-selected call/permutation budget is exhausted first.
pub fn try_canonicalize(
    ds: &RdfDataset,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Canonicalized, CanonError> {
    try_canonicalize_with(ds, CanonHash::Sha256, control)
}

/// Explicit-hash-algorithm form of [`try_canonicalize`].
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] if any term is an IRI in
/// [`RESERVED_NAMESPACE`]; [`CanonError::BudgetExceeded`] if the n-degree search's
/// caller-selected call/permutation budget is exhausted first.
pub fn try_canonicalize_with(
    ds: &RdfDataset,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Canonicalized, CanonError> {
    try_canonicalize_view(ds, hash, control)
}

/// Canonicalize any [`DatasetView`] under profile [`CANON_PROFILE_ID`] with an
/// explicit hash algorithm — the view-generic form of [`try_canonicalize_with`], and the
/// function that one delegates to.
///
/// Nothing is materialized: the algorithm reads `view`'s quads, its RDF 1.2 reifier
/// and annotation rows and its term table in place, so a composite or delta view
/// canonicalizes without ever building an [`RdfDataset`]. The result's
/// [`nquads`](Canonicalized::nquads) carry no view-local ids, so a composite view and
/// the flat dataset holding the same content produce byte-equal canonical documents;
/// [`labels`](Canonicalized::labels) is keyed on `view`'s OWN ids.
///
/// The hash algorithm is explicit here rather than split across a `_with` twin: the
/// `_with` pair on the `&RdfDataset` side exists to keep its long-standing default
/// spelling, and duplicating that split over the view surface would double it for no
/// added expressiveness.
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] if any term of `view` is an IRI in
/// [`RESERVED_NAMESPACE`]; [`CanonError::BudgetExceeded`] if the n-degree search's
/// caller-selected call/permutation budget is exhausted first.
/// [`CanonError::Read`] retains the original [`DatasetView::ReadError`] if either
/// readiness check fails; no canonical result is published or cause formatted.
pub fn try_canonicalize_view<D: DatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Canonicalized<D::Id>, CanonError<D::ReadError>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::Overlay,
            None,
            CanonOutput::Document,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                CanonState::new(
                    view,
                    CanonScope::Dataset,
                    CanonPresentation::Overlay,
                    hash,
                    run,
                )
                .run_fallible()
            })
            .map_err(CanonError::Read)?
        },
    )
}

/// BLAKE3 over the overlay canonical document, with one measured run covering
/// source checks, label search, serialization and interruptible digest output.
/// The digest's content bytes are independent of the selected search ceiling.
///
/// # Errors
/// The original source/profile/control refusals of [`try_canonicalize_view`].
pub fn try_canonical_blake3_view<D: DatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<[u8; 32], CanonError<D::ReadError>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::Overlay,
            None,
            CanonOutput::Blake3Digest,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                CanonState::new(
                    view,
                    CanonScope::Dataset,
                    CanonPresentation::Overlay,
                    hash,
                    run,
                )
                .digest_fallible(purrdf_hash::blake3::Hasher::new())
            })
            .map_err(CanonError::Read)?
        },
    )
}

/// SHA-256 over the overlay canonical document, with digest output inside the
/// same measured source-checkpoint boundary as canonical labeling.
///
/// # Errors
/// The original source/profile/control refusals of [`try_canonicalize_view`].
pub fn try_canonical_sha256_view<D: DatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<ContentDigest, CanonError<D::ReadError>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::Overlay,
            None,
            CanonOutput::Sha256Digest,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                CanonState::new(
                    view,
                    CanonScope::Dataset,
                    CanonPresentation::Overlay,
                    hash,
                    run,
                )
                .digest_fallible(Sha256::new())
                .map(ContentDigest::from_raw)
            })
            .map_err(CanonError::Read)?
        },
    )
}

/// The document and digest produced within one canonical search boundary.
type CanonicalDigestResult<I, E> = Result<(Canonicalized<I>, ContentDigest), CanonError<E>>;

/// Return the overlay canonical document and its SHA-256 identity from one search.
/// Both outputs are completed within the original source checkpoint and stop boundary.
///
/// # Errors
/// The original source/profile/control refusals of [`try_canonicalize_view`].
pub fn try_canonicalize_sha256_view<D: DatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> CanonicalDigestResult<D::Id, D::ReadError> {
    canonical_sha256_view(view, hash, control)
}

fn canonical_sha256_view<D: DatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> CanonicalDigestResult<D::Id, D::ReadError> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::Overlay,
            None,
            CanonOutput::DocumentSha256Digest,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                let canonical = CanonState::new(
                    view,
                    CanonScope::Dataset,
                    CanonPresentation::Overlay,
                    hash,
                    run,
                )
                .run_fallible()?;
                let digest = digest_document(canonical.nquads(), run)
                    .map_err(CanonError::with_read_error)?;
                Ok((canonical, digest))
            })
            .map_err(CanonError::Read)?
        },
    )
}

pub(super) fn check_stop(stop: Option<&dyn crate::StopSignal>) -> Result<(), CanonError> {
    if crate::governor::is_stopped(stop) {
        Err(CanonError::Stopped)
    } else {
        Ok(())
    }
}

/// Run structural comparison preparation with the caller's original stop and receipts.
/// No canonical search events are charged. The callback polls the supplied stop
/// during its work; successful completion also requires the final native stop check.
///
/// # Errors
/// Preserves receipt storage refusal before the callback starts, the callback's
/// refusal, or the final native cancellation refusal.
pub fn comparison_preparation<T, E: From<CanonError>>(
    control: &mut CanonicalizationControl<'_>,
    operation: impl FnOnce(Option<&dyn crate::StopSignal>) -> Result<T, E>,
) -> Result<T, E> {
    control.run(
        SearchRequest::ComparisonPreparation,
        |cause| E::from(CanonError::Storage(cause)),
        |run| {
            let result = operation(run.stop())?;
            run.check_stop().map_err(|_| E::from(CanonError::Stopped))?;
            Ok(result)
        },
    )
}

/// Canonicalize the subgraph of `view` asserted in the named graph `graph` (an IRI),
/// with the graph slot erased — the per-graph identity a carrier digest pins.
///
/// Selection is graph-FAITHFUL and emission graph-ERASING, uniformly across both
/// layers, exactly as
/// [`RdfDataset::project_graph`](super::dataset::RdfDataset::project_graph)
/// defines it: a base quad contributes when its graph slot is `graph`, and a reifier
/// declaration or annotation row contributes when **its own** graph slot is `graph`;
/// each is canonicalized with no graph name. The statement layer is keyed per graph in
/// this IR, so one reifier id may be declared and annotated independently in two
/// graphs and only the rows belonging to `graph` are admitted — the digest is a
/// function of `graph`'s content ALONE.
///
/// The difference from the projection route is that no projection exists: the rows are
/// selected through a [`GraphMatch::Named`] pattern probe and the side tables' own
/// graph slots, so the output is byte-identical to canonicalizing the materialized
/// projection without building it. A `graph` this view interns nowhere, or interns but
/// never uses as a graph name, names no rows and canonicalizes to the empty document —
/// absence is an empty subgraph, never an error.
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] if any term of the selected subgraph is an IRI
/// in [`RESERVED_NAMESPACE`]; [`CanonError::BudgetExceeded`] on a pathologically
/// symmetric blank graph. The sweep is scoped to the subgraph, so a reserved IRI in
/// ANOTHER graph does not refuse this one — the projection route has exactly that
/// property, and a per-graph digest that refused on a neighbour's content would not be
/// a function of `graph` alone.
/// [`CanonError::Read`] retains a backing read failure unchanged, even when the
/// read became incomplete during the graph-scoped computation.
pub fn try_canonicalize_graph_view<D: DatasetView>(
    view: &D,
    graph: &str,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Canonicalized<D::Id>, CanonError<D::ReadError>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::Overlay,
            Some(graph),
            CanonOutput::Document,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                run.check_stop().map_err(|_| CanonError::Stopped)?;
                match graph_scope(view, graph) {
                    Some(scope) => {
                        CanonState::new(view, scope, CanonPresentation::Overlay, hash, run)
                            .run_fallible()
                    }
                    None => {
                        run.phase(CanonPhase::Output);
                        empty_canonicalized(view, CanonPresentation::Overlay, run.stop())
                    }
                }
            })
            .map_err(CanonError::Read)?
        },
    )
}

/// The SHA-256 [`ContentDigest`] of one named graph's canonical form, returning a
/// typed [`CanonError`] on refusal.
///
/// # Errors
/// Exactly [`try_canonicalize_graph_view`]'s refusals, unchanged.
pub fn try_graph_digest_view<D: DatasetView>(
    view: &D,
    graph: &str,
    control: &mut CanonicalizationControl<'_>,
) -> Result<ContentDigest, CanonError<D::ReadError>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            CanonHash::Sha256,
            CanonPresentation::Overlay,
            Some(graph),
            CanonOutput::Sha256Digest,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            view.checked_read(|view| {
                run.check_stop().map_err(|_| CanonError::Stopped)?;
                match graph_scope(view, graph) {
                    Some(scope) => CanonState::new(
                        view,
                        scope,
                        CanonPresentation::Overlay,
                        CanonHash::Sha256,
                        run,
                    )
                    .digest_fallible(Sha256::new())
                    .map(ContentDigest::from_raw),
                    None => {
                        let empty =
                            empty_canonicalized(view, CanonPresentation::Overlay, run.stop())?;
                        digest_document(empty.nquads(), run).map_err(CanonError::with_read_error)
                    }
                }
            })
            .map_err(CanonError::Read)?
        },
    )
}

fn digest_document(document: &str, run: &SearchRun<'_>) -> Result<ContentDigest, CanonError> {
    run.phase(CanonPhase::Output);
    let mut digest = Sha256::new();
    for chunk in document.as_bytes().chunks(64 * 1024) {
        run.check_stop().map_err(|_| CanonError::Stopped)?;
        digest.update(chunk);
    }
    run.check_stop().map_err(|_| CanonError::Stopped)?;
    Ok(ContentDigest::from_raw(digest.finalize()))
}

// -----------------------------------------------------------------------------
// The flat-presentation, fault-aware entry points.
//
// Every function below composes two things the overlay-pinned family above never
// had to: the [`FlatAssertion`](CanonPresentation::FlatAssertion) presentation, and
// [`checkpointed_drain`]'s two-checkpoint completeness law over a
// [`FallibleDatasetView`]. A canonical run internally drains `view` several times
// over one call — component collection runs once to build [`CanonState`], once more
// for the reserved-vocabulary sweep, and once more to serialize the result (three
// passes, not one) — and [`checkpointed_drain`] does not checkpoint each pass
// individually: it samples [`FallibleDatasetView::operation_status`] once before the
// FIRST of those passes and once after the LAST, bracketing the whole run rather than
// each pass on its own. That is sufficient rather than a gap, because a view's fault
// is STICKY once raised (`FallibleDatasetView`'s own contract: "the first operational
// failure becomes sticky, every iterator stops yielding"), so a fault raised during
// ANY internal pass is still observable at the final sample — the AFTER checkpoint is
// what refuses a view that faulted BETWEEN internal passes, not only one already
// broken before the run began.
// -----------------------------------------------------------------------------

/// The `Result` shape [`try_canonicalize_flat_view`] and
/// [`try_canonicalize_flat_graph_view`] share. Named purely to satisfy clippy's
/// `type_complexity` lint on a signature that nests one generic inside another —
/// the type itself hides nothing a caller could not already see spelled out.
type FlatViewResult<D> = Result<
    Canonicalized<<D as DatasetView>::Id>,
    ViewCanonError<<D as FallibleDatasetView>::Error, <D as FallibleDatasetView>::Evidence>,
>;

/// Canonicalize any [`FallibleDatasetView`] under profile [`CANON_PROFILE_ID`] in the
/// [`FlatAssertion`](CanonPresentation::FlatAssertion) presentation
/// ([`CANON_PRESENTATION_FLAT_ASSERTION_ID`] /
/// [`CANON_PRESENTATION_FLAT_ASSERTION_VERSION`]), with an explicit hash algorithm —
/// the flat-presentation, fault-aware sibling of [`try_canonicalize_view`].
///
/// Where [`try_canonicalize_view`] emits the RDFC-1.0 overlay — a reifier or
/// annotation row rendered through the profile's reserved sentinel IRIs — this entry
/// point emits every statement-layer row as an ORDINARY quad carrying its row's own
/// real predicate (`rdf:reifies`, or the annotation's own predicate); a row that
/// already exists as a genuine base quad is emitted exactly once (the id-level dedup
/// law). What is ADMITTED is unchanged from the overlay — only what is EMITTED
/// differs — so the refusals below are exactly [`try_canonicalize_view`]'s.
///
/// [`Canonicalized::nquads`] is isomorphism-invariant, exactly as under the overlay:
/// two isomorphic views produce byte-equal flat documents. [`Canonicalized::labels`]
/// is invariant only UP TO AUTOMORPHISM — where a graph carries a nontrivial
/// automorphism, the n-degree search's tie-break among otherwise-equivalent
/// candidates is enumeration-order-dependent, so two isomorphic-but-not-identical
/// views may assign automorphic blanks different (but structurally equivalent)
/// labels. Label issuance does not read the presentation axis at all, so this is the
/// same caveat the overlay carries, unchanged.
///
/// See the module-level note above this function for why bracketing the run's THREE
/// internal drain passes with only two checkpoints is complete rather than a gap.
///
/// # Implementor obligation
/// Like every consumer generic over `D: DatasetView` that takes a whole pass over a
/// view (see the termination and snapshot-ingestion obligations documented on
/// [`DatasetView`] itself), this entry point trusts that `view` presents
/// structurally valid rows. A view that never passed freeze validation and hands
/// this function a dangling or cyclic reference has committed a contract violation
/// of its own making — one this function can neither detect nor recover from.
///
/// # Errors
/// [`ViewCanonError::Refused`] wrapping [`CanonError::ReservedVocabulary`] if any
/// term of `view` is an IRI in [`RESERVED_NAMESPACE`]; wrapping
/// [`CanonError::BudgetExceeded`] if the n-degree search's call/permutation budget
/// is exhausted first. [`ViewCanonError::NotReady`] if either
/// checkpoint observes the view's backing data at fault.
pub fn try_canonicalize_flat_view<D: FallibleDatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> FlatViewResult<D> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::FlatAssertion,
            None,
            CanonOutput::Document,
        ),
        |cause| ViewCanonError::Refused(CanonError::Storage(cause)),
        |cause| ViewCanonError::Refused(CanonError::Read(cause)),
        |run| match checkpointed_drain(view, |v| {
            CanonState::new(
                v,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                hash,
                run,
            )
            .run_fallible()
        }) {
            Ok(Ok(canonicalized)) => Ok(canonicalized),
            Ok(Err(refused)) => Err(ViewCanonError::Refused(refused)),
            Err(failure) => Err(failure.into()),
        },
    )
}

/// Canonicalize one named graph of any [`FallibleDatasetView`] in the
/// [`FlatAssertion`](CanonPresentation::FlatAssertion) presentation — the graph
/// scope of [`try_canonicalize_graph_view`] composed with
/// [`try_canonicalize_flat_view`]'s presentation and fault-checkpointing. Selection
/// is exactly [`try_canonicalize_graph_view`]'s rule (graph-FAITHFUL selection,
/// graph-ERASING emission); a `graph` the view interns nowhere, or interns but never
/// uses as a graph name, canonicalizes to the empty document rather than an error,
/// exactly as there. See [`try_canonicalize_flat_view`] for the presentation, the
/// labels-up-to-automorphism caveat, and the checkpoint-brackets-the-whole-run law
/// this entry point shares.
///
/// # Errors
/// Exactly [`try_canonicalize_flat_view`]'s refusals, scoped to the selected
/// subgraph: a reserved IRI in ANOTHER graph does not refuse this one.
pub fn try_canonicalize_flat_graph_view<D: FallibleDatasetView>(
    view: &D,
    graph: &str,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> FlatViewResult<D> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::FlatAssertion,
            Some(graph),
            CanonOutput::Document,
        ),
        |cause| ViewCanonError::Refused(CanonError::Storage(cause)),
        |cause| ViewCanonError::Refused(CanonError::Read(cause)),
        |run| match checkpointed_drain(view, |v| {
            run.check_stop().map_err(|_| CanonError::Stopped)?;
            match graph_scope(v, graph) {
                Some(scope) => {
                    CanonState::new(v, scope, CanonPresentation::FlatAssertion, hash, run)
                        .run_fallible()
                }
                None => {
                    run.phase(CanonPhase::Output);
                    empty_canonicalized(v, CanonPresentation::FlatAssertion, run.stop())
                }
            }
        }) {
            Ok(Ok(canonicalized)) => Ok(canonicalized),
            Ok(Err(refused)) => Err(ViewCanonError::Refused(refused)),
            Err(failure) => Err(failure.into()),
        },
    )
}

/// Whether any [`FallibleDatasetView`] is admissible to canonicalization under
/// profile [`CANON_PROFILE_ID`] — the flat-presentation, fault-aware sibling of
/// [`check_admissible_view`]. Admissibility does not depend on presentation (see
/// [`CanonPresentation::FlatAssertion`]'s documentation: only what is EMITTED
/// differs, never what is ADMITTED), so this predicate agrees with
/// [`check_admissible_view`] on every input; it exists so a flat-presentation caller
/// can screen a view before deciding whether to canonicalize it, exactly as
/// [`check_admissible_view`] does for the overlay. See
/// [`try_canonicalize_flat_view`] for the checkpoint-brackets-the-whole-run law this
/// entry point shares.
///
/// # Errors
/// [`ViewCanonError::Refused`] wrapping [`CanonError::ReservedVocabulary`] naming the
/// least offending `(position, iri)`. [`ViewCanonError::NotReady`] if either
/// checkpoint observes the view's backing data at fault.
pub fn check_admissible_flat_view<D: FallibleDatasetView>(
    view: &D,
) -> Result<(), ViewCanonError<D::Error, D::Evidence>> {
    match checkpointed_drain(view, |v| {
        reserved_vocabulary(v, CanonScope::Dataset, CanonPresentation::FlatAssertion)
    }) {
        Ok(Ok(None)) => Ok(()),
        Ok(Ok(Some(violation))) => Err(ViewCanonError::Refused(CanonError::ReservedVocabulary(
            violation,
        ))),
        Ok(Err(cause)) => Err(ViewCanonError::Refused(cause)),
        Err(failure) => Err(failure.into()),
    }
}

/// The SHA-256 [`ContentDigest`] of `view`'s WHOLE-DATASET flat canonical
/// form — the [`FlatAssertion`](CanonPresentation::FlatAssertion) sibling of
/// [`try_graph_digest_view`], taken over the whole dataset
/// rather than one named graph (this module offers no flat PER-GRAPH digest entry
/// point). `hash` selects only the RDFC label-issuance algorithm inside the
/// canonicalization; the digest over the resulting document is unconditionally
/// SHA-256, exactly as every other [`ContentDigest`] in this module. The document
/// is not built: each canonical line is hashed as it is produced, in final order.
/// Equal to [`ContentDigest::of`] applied to [`try_canonicalize_flat_view`]'s
/// [`Canonicalized::nquads`] under the same `hash`.
///
/// # Errors
/// Exactly [`try_canonicalize_flat_view`]'s refusals, unchanged.
pub fn try_flat_digest_view<D: FallibleDatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<ContentDigest, ViewCanonError<D::Error, D::Evidence>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::FlatAssertion,
            None,
            CanonOutput::Sha256Digest,
        ),
        |cause| ViewCanonError::Refused(CanonError::Storage(cause)),
        |cause| ViewCanonError::Refused(CanonError::Read(cause)),
        |run| match checkpointed_drain(view, |view| {
            CanonState::new(
                view,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                hash,
                run,
            )
            .digest_fallible(Sha256::new())
            .map(ContentDigest::from_raw)
        }) {
            Ok(result) => result.map_err(ViewCanonError::Refused),
            Err(failure) => Err(failure.into()),
        },
    )
}

/// BLAKE3-256 (unkeyed) over exactly the bytes of the flat canonical N-Quads
/// document, which [`try_canonicalize_flat_view`] would return as
/// [`Canonicalized::nquads`]: every line in the
/// [`FlatAssertion`](CanonPresentation::FlatAssertion) presentation, in final
/// sorted, deduplicated order, `'\n'`-terminated. The lines are fed to the hasher
/// as they are produced and the document is never built. `hash` selects only the
/// RDFC blank-label hash inside the canonicalization, as on
/// [`try_flat_digest_view`]; the output digest is always BLAKE3. The run's
/// receipt records [`CanonOutput::Blake3Digest`].
///
/// # Errors
/// Exactly [`try_canonicalize_flat_view`]'s refusals, except that no document or
/// label payload is admitted to the owned workspace, so a run refused only for
/// that admission succeeds here.
pub fn try_flat_blake3_view<D: FallibleDatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<[u8; 32], ViewCanonError<D::Error, D::Evidence>> {
    control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::FlatAssertion,
            None,
            CanonOutput::Blake3Digest,
        ),
        |cause| ViewCanonError::Refused(CanonError::Storage(cause)),
        |cause| ViewCanonError::Refused(CanonError::Read(cause)),
        |run| match checkpointed_drain(view, |view| {
            CanonState::new(
                view,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                hash,
                run,
            )
            .digest_fallible(purrdf_hash::blake3::Hasher::new())
        }) {
            Ok(result) => result.map_err(ViewCanonError::Refused),
            Err(failure) => Err(failure.into()),
        },
    )
}

/// The BLAKE3-256 digest of a flat canonical document and its length in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FlatBlake3Measured {
    /// The unkeyed BLAKE3-256 digest of the document, as [`try_flat_blake3_view`] returns it.
    pub digest: [u8; 32],
    /// The document's length in bytes, as `Canonicalized::nquads().len()` of
    /// [`try_canonicalize_flat_view`] reports it.
    pub bytes: u64,
}

/// [`try_flat_blake3_view`] that also returns the document's length in bytes,
/// counted as the same bytes are hashed in one streaming run. The document is
/// never built and no document or label payload is admitted to the owned
/// workspace.
///
/// # Errors
/// Exactly [`try_flat_blake3_view`]'s refusals.
pub fn try_flat_blake3_measured_view<D: FallibleDatasetView>(
    view: &D,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<FlatBlake3Measured, ViewCanonError<D::Error, D::Evidence>> {
    let mut bytes = 0u64;
    let digest = control.run_in_view(
        view,
        SearchRequest::rdfc(
            hash,
            CanonPresentation::FlatAssertion,
            None,
            CanonOutput::Blake3Digest,
        ),
        |cause| ViewCanonError::Refused(CanonError::Storage(cause)),
        |cause| ViewCanonError::Refused(CanonError::Read(cause)),
        |run| match checkpointed_drain(view, |view| {
            CanonState::new(
                view,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                hash,
                run,
            )
            .digest_fallible(output::Counting::new(
                purrdf_hash::blake3::Hasher::new(),
                &mut bytes,
            ))
        }) {
            Ok(result) => result.map_err(ViewCanonError::Refused),
            Err(failure) => Err(failure.into()),
        },
    )?;
    Ok(FlatBlake3Measured { digest, bytes })
}

/// The [`CanonScope`] naming `graph` in `view`, or `None` when `view` interns no such
/// IRI (so no quad or statement row can carry it as a graph name).
fn graph_scope<D: DatasetView>(view: &D, graph: &str) -> Option<CanonScope<D::Id>> {
    view.require_named_graphs().ok()?;
    view.term_id_if_ready(&TermValue::iri(graph))
        .map(CanonScope::Graph)
}

/// The canonical form of an empty selection: the empty document, no labels, under
/// the caller-stated `presentation` (an empty document is the same bytes under
/// either presentation, but the caller's own family is still the one reported).
fn empty_canonicalized<D: DatasetView>(
    view: &D,
    presentation: CanonPresentation,
    stop: Option<&dyn crate::StopSignal>,
) -> Result<Canonicalized<D::Id>, CanonError<D::ReadError>> {
    result::ResultBuilder::new(view, presentation)?.finish(stop)
}

/// Relabel every blank node of `ds` to its canonical `c14n{n}` label at
/// [`BlankScope::DEFAULT`], returning a NEW frozen dataset with all other
/// terms, quads, reifiers, annotations, named-graph declarations, and quad
/// source locations preserved.
///
/// This is the "choose the labels yourself" recourse. Serialization is already
/// total — the serializers escape a blank label illegal in the target syntax's
/// alphabet (see [`crate::blank_label`]) — but the escape is a mechanical
/// rewrite of whatever the caller happened to hold, while this operation issues
/// labels from graph structure, before egress, so the document carries a
/// principled labeling the caller picked rather than an escape. The `c14n{n}`
/// labels come from [`try_canonicalize`], so they are ASCII alphanumerics
/// (legal as `BLANK_NODE_LABEL` and as an XML `NCName` alike) and
/// isomorphism-invariant — two isomorphic inputs relabel to the same canonical
/// labeling, and relabeling is idempotent (relabeling a relabeled dataset
/// changes nothing up to canonical bytes).
///
/// Collapsing every blank to [`BlankScope::DEFAULT`] is sound because canonical
/// labels are already unique across the whole dataset, so no two distinct
/// blanks can collide in the single scope.
///
/// The non-serialized derived side tables (`content_ids`,
/// `predecessors`/`predecessor_chain`) survive the rewrite: `ds`'s
/// [`ContentIdScheme`](crate::ContentIdScheme) (and derivation predicate, if
/// configured) is carried forward onto the output via the crate-private
/// `rebuild_dataset` helper (see [`super::skolem`]), so content addressing
/// re-derives from the (here, unchanged) IRI bytes and the predecessor index
/// resolves over the carried-forward annotation table exactly as it did on
/// `ds`.
///
/// A blank node that canonicalization cannot observe — a blank DECLARED as a
/// named graph that owns no quads (declaration-only) — still gets a fresh
/// `c14n{n}` label, continuing the canonical numbering in ascending
/// `(label, scope)` value order, so the output never leaks a hostile label.
///
/// # Errors
/// Propagates [`try_canonicalize`]'s refusals unchanged:
/// [`CanonError::ReservedVocabulary`] if any term is an IRI in
/// [`RESERVED_NAMESPACE`]; [`CanonError::BudgetExceeded`] on a pathologically
/// symmetric blank graph (adversarial input never panics here).
pub fn canonical_relabel(
    ds: &RdfDataset,
    control: &mut CanonicalizationControl<'_>,
) -> Result<RdfDataset, CanonError> {
    control.run_in_view(
        ds,
        SearchRequest::rdfc(
            CanonHash::Sha256,
            CanonPresentation::Overlay,
            None,
            CanonOutput::RelabeledDataset,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| relabel_recording(ds, |_, _| {}, run),
    )
}

/// A native canonical relabeling paired with the term mapping established by
/// its rebuild. Constructed by [`canonical_relabel_with_mapping`].
///
/// The mapping is local to the exact input dataset and this output. It is not a
/// persistent identifier, provenance certificate, or assertion of semantic
/// equivalence beyond the relabeling operation.
#[derive(Debug)]
pub struct CanonicalRelabeling {
    /// The canonical native dataset; never rendered or reparsed.
    dataset: RdfDataset,
    /// Source-indexed output IDs; dictionary-only unused terms remain absent.
    terms: Box<[Option<TermId>]>,
}

impl CanonicalRelabeling {
    /// Borrow the rewritten dataset, including its RDF 1.2 record surfaces.
    #[must_use]
    pub const fn dataset(&self) -> &RdfDataset {
        &self.dataset
    }

    /// Map a term from the **exact input dataset** into [`Self::dataset`].
    ///
    /// Returns `None` for unused dictionary entries that were not reached by
    /// the rebuild, or IDs beyond the input dictionary. Datatype terms, nested
    /// triple components, composite embedded blanks and already-interned IRIs,
    /// reifier/annotation terms and declaration-only graphs are included.
    ///
    /// Like other [`TermId`] APIs, this cannot detect a same-index ID belonging
    /// to another dataset. Neither input nor output IDs may be persisted as
    /// portable identities. Resolve them and bind any durable records to the
    /// identity of the exact source and output datasets.
    #[must_use]
    pub fn map_term(&self, source: TermId) -> Option<TermId> {
        self.terms.get(source.index()).copied().flatten()
    }

    /// Consume the result, discarding its dataset-local mapping.
    /// Translate source handles before calling this method if needed.
    #[must_use]
    pub fn into_dataset(self) -> RdfDataset {
        self.dataset
    }
}

/// Canonically relabel a native dataset and retain its exact term mapping.
///
/// Shares [`canonical_relabel`]'s one canonical-label search and one native
/// rebuild. No canonical document is rendered, parsed or searched again to
/// recover term correspondence. Recording uses four bytes per input term and
/// constant-time lookup; the existing [`canonical_relabel`] allocates no map.
/// All native records and side tables preserved by that function are preserved
/// here as well. Mapping is observational: it never skips positional checks.
///
/// # Errors
/// Returns [`canonical_relabel`]'s refusals or [`CanonError::Storage`] when
/// the term mapping cannot be allocated.
pub fn canonical_relabel_with_mapping(
    ds: &RdfDataset,
    control: &mut CanonicalizationControl<'_>,
) -> Result<CanonicalRelabeling, CanonError> {
    control.run_in_view(
        ds,
        SearchRequest::rdfc(
            CanonHash::Sha256,
            CanonPresentation::Overlay,
            None,
            CanonOutput::RelabeledMapping,
        ),
        CanonError::Storage,
        CanonError::Read,
        |run| {
            run.check_stop().map_err(|_| CanonError::Stopped)?;
            let mut mapping = RelabelMapping::new(ds)?;
            let dataset =
                relabel_recording(ds, |source, target| mapping.record(&source, target), run)?;
            Ok(mapping.finish(dataset))
        },
    )
}

/// A source term reached either directly or inside a composite literal.
enum RelabelSource<'a, I = TermId> {
    /// A source dictionary ID encountered by the native rebuild.
    Term(I),
    /// A lexical or implicit reifier IRI; only the mapping consumer looks it up.
    IndirectIri(&'a str),
}

/// Resident term correspondence shared by both native relabeling families.
struct RelabelMapping<'a> {
    source: &'a RdfDataset,
    terms: Box<[Option<TermId>]>,
}

impl<'a> RelabelMapping<'a> {
    fn new(source: &'a RdfDataset) -> Result<Self, CanonError> {
        let count = source.term_count();
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = Memory::new(&mut resident);
        let mut terms = Vec::new();
        memory
            .reserve(&mut terms, count)
            .map_err(CanonError::Storage)?;
        terms.resize(count, None);
        let terms = memory.boxed_slice(terms).map_err(CanonError::Storage)?;
        Ok(Self { source, terms })
    }

    fn record(&mut self, source: &RelabelSource<'_>, target: TermId) {
        let source = match source {
            RelabelSource::Term(id) => Some(*id),
            RelabelSource::IndirectIri(iri) => self.source.term_id_by_iri(iri),
        };
        if let Some(source) = source {
            // A rewrite is one pure function of the frozen source dataset, so every
            // occurrence of a term yields the same target; this is not view-reachable.
            let slot = &mut self.terms[source.index()];
            assert!(
                slot.is_none_or(|previous| previous == target),
                "a canonical term rewrite must agree across occurrences"
            );
            *slot = Some(target);
        }
    }

    fn finish(self, dataset: RdfDataset) -> CanonicalRelabeling {
        CanonicalRelabeling {
            dataset,
            terms: self.terms,
        }
    }
}

/// Shared label search and native traversal. The no-op recorder monomorphizes
/// away, including the embedded-IRI lookup needed only by the mapped result.
fn relabel_recording(
    ds: &RdfDataset,
    record: impl FnMut(RelabelSource<'_>, TermId),
    run: &SearchRun<'_>,
) -> Result<RdfDataset, CanonError> {
    // The typed consumer needs the issued labels, not a serialized document.
    // Keep the exact admission/search algorithm shared with text canonicalization
    // and borrow its label table without rendering or cloning it.
    CanonState::new(
        ds,
        CanonScope::Dataset,
        CanonPresentation::Overlay,
        CanonHash::Sha256,
        run,
    )
    .with_issued_labels(|state, _| {
        let labels = &state.canonical;
        rebuild_with_labels(
            ds,
            ds.rebuild_builder(),
            |handle| ds.location_of(handle).cloned(),
            labels.order().len(),
            |id| labels.issued_for(id),
            record,
            run,
        )
    })
}

/// Rewrite `ds` with each blank node of `labels` at its label and every other
/// term unchanged, reaching inside composite literals so an embedded blank
/// node takes the same label as the node elsewhere. The one rewrite both
/// canonical families share.
fn rebuild_with_labels<'a, D: DatasetView>(
    view: &D,
    builder: super::builder::RdfDatasetBuilder,
    location: impl Fn(QuadHandle) -> Option<crate::RdfLocation>,
    label_count: usize,
    labels: impl Fn(D::Id) -> Option<&'a str>,
    record: impl FnMut(RelabelSource<'_, D::Id>, TermId),
    run: &'a SearchRun<'a>,
) -> Result<RdfDataset, CanonError<D::ReadError>> {
    let mut relabeler = relabeler_for(view, label_count, labels, record, run)?;
    let result = super::skolem::rebuild_view(view, builder, location, &mut relabeler);
    finish_rebuild(result, run)
}

/// Prepare the [`canonical_relabel`] mapper over `view`: collect the
/// declaration-only blank graphs and admit the continuation labels, then enter
/// the output phase.
fn relabeler_for<'a, D: DatasetView, R, L>(
    view: &D,
    label_count: usize,
    labels: L,
    record: R,
    run: &'a SearchRun<'a>,
) -> Result<CanonicalRelabeler<'a, D::Id, R, L>, CanonError<D::ReadError>>
where
    R: FnMut(RelabelSource<'_, D::Id>, TermId),
    L: Fn(D::Id) -> Option<&'a str>,
{
    // Declaration-only blank graphs are invisible to canonicalization (they own
    // no statement), so continue the canonical numbering over them in a
    // value-deterministic order.
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = Memory::new(&mut resident);
    let mut unseen = Vec::new();
    // A graph-free session latches a refusal when asked for graphs.
    let graphs = view
        .supports_named_graphs()
        .then(|| view.named_graphs().filter(|&graph| labels(graph).is_none()))
        .into_iter()
        .flatten();
    for graph in graphs {
        let guard = view.resolve(graph).map_err(CanonError::Read)?;
        if let TermRef::Blank { label, scope } = guard.term() {
            let mut owned = String::new();
            memory.reserve_string(&mut owned, label.len())?;
            owned.push_str(label);
            memory.push(&mut unseen, (owned, scope, graph))?;
        }
    }
    unseen.sort_unstable();
    let mut continuation_label = String::new();
    if let Some(last) = unseen.len().checked_sub(1) {
        let last = label_count
            .checked_add(last)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        let width = last.checked_ilog10().unwrap_or(0) as usize + 1;
        memory.reserve_string(&mut continuation_label, CANON_PREFIX.len() + width)?;
    }
    run.phase(CanonPhase::Output);
    Ok(CanonicalRelabeler {
        labels,
        unseen,
        label_count,
        continuation_label,
        record,
        stop: run.stop(),
    })
}

/// Map a finished rebuild's failure to the canonical error and honour a stop
/// requested while it ran.
fn finish_rebuild<R>(
    result: Result<RdfDataset, super::skolem::ViewRebuildError<CanonError, R>>,
    run: &SearchRun<'_>,
) -> Result<RdfDataset, CanonError<R>> {
    let result = result.map_err(|error| match error {
        super::skolem::ViewRebuildError::Mapper(error) => error.with_read_error(),
        super::skolem::ViewRebuildError::Read(error) => CanonError::Read(error),
        super::skolem::ViewRebuildError::ForeignId => CanonError::SourceInconsistent,
    })?;
    run.check_stop().map_err(|_| CanonError::Stopped)?;
    Ok(result)
}

/// The [`canonical_relabel`] mapper: blanks take their issued `c14n{n}` label
/// at [`BlankScope::DEFAULT`]; every other term passes through unchanged.
struct CanonicalRelabeler<'a, I, R, L> {
    stop: Option<&'a dyn crate::StopSignal>,
    /// The canonicalization's issued labels ([`Canonicalized::labels`]).
    labels: L,
    /// The source order determining each declaration-only graph's continuation rank.
    unseen: Vec<(String, BlankScope, I)>,
    /// The first continuation ordinal, after all issued labels.
    label_count: usize,
    /// One admitted spelling buffer reused across all continuation labels.
    continuation_label: String,
    /// Receives actual term pairs during the same rebuild traversal.
    record: R,
}

impl<'a, I: ViewTermId, R, L> TermMapper<I> for CanonicalRelabeler<'a, I, R, L>
where
    R: FnMut(RelabelSource<'_, I>, TermId),
    L: Fn(I) -> Option<&'a str>,
{
    type Error = CanonError;

    fn map_blank(
        &mut self,
        builder: &mut super::builder::RdfDatasetBuilder,
        id: I,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, CanonError> {
        check_stop(self.stop)?;
        let label = if let Some(label) = (self.labels)(id) {
            label
        } else {
            // The rebuild visits only blanks in statements or named graph
            // declarations. A blank with no issued label is a declaration
            // collected from this same frozen dataset.
            // INVARIANT: `unseen` holds every such blank of this same frozen dataset.
            let rank = self
                .unseen
                .binary_search_by(|(spelling, at, source)| {
                    (spelling.as_str(), *at, *source).cmp(&(label, scope, id))
                })
                .expect("every declaration-only blank graph has a continuation rank");
            // The largest rank and its spelling were admitted before the rebuild.
            let ordinal = self.label_count + rank;
            self.continuation_label.clear();
            let mut resident = purrdf_lex::allocation::Resident;
            Memory::resume(&mut resident, self.continuation_label.capacity()).append_text(
                &mut self.continuation_label,
                |out| {
                    out.push_str(CANON_PREFIX);
                    // The admitted sink retains any failure.
                    let _ = write!(out, "{ordinal}");
                },
            )?;
            &self.continuation_label
        };
        Ok(builder.intern_blank(label, BlankScope::DEFAULT)?)
    }

    fn map_iri(
        &mut self,
        builder: &mut super::builder::RdfDatasetBuilder,
        iri: &str,
        _iri_only: bool,
    ) -> Result<TermId, CanonError> {
        check_stop(self.stop)?;
        Ok(builder.intern_iri(iri)?)
    }

    fn record_term(&mut self, source: I, target: TermId) {
        (self.record)(RelabelSource::Term(source), target);
    }

    fn record_embedded_iri(&mut self, iri: &str, target: TermId) {
        (self.record)(RelabelSource::IndirectIri(iri), target);
    }

    fn record_reifier_predicate(&mut self, builder: &super::builder::RdfDatasetBuilder) {
        if let Some(target) = builder.reifies_predicate() {
            (self.record)(RelabelSource::IndirectIri(RDF_REIFIES), target);
        }
    }
}

/// Whether `ds` is admissible to canonicalization under profile
/// [`CANON_PROFILE_ID`] — i.e. carries no IRI in [`RESERVED_NAMESPACE`] outside the
/// overlay's own lowered shapes, which are folded back rather than refused (module
/// documentation).
///
/// Exposed separately so a dataset can be screened at ADMISSION, before it is
/// stored, rather than only at the moment identity is minted. A store that admits
/// an inadmissible dataset has not been compromised — canonicalization will still
/// refuse it — but it has accepted bytes it can never canonicalize, and finding
/// that out at write time is strictly better than at read time.
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] names the least offending `(position, iri)`.
/// Owned admission or physical refusal construction can also fail.
pub fn check_admissible(ds: &RdfDataset) -> Result<(), CanonError> {
    check_admissible_view(ds)
}

/// Whether any [`DatasetView`] is admissible to canonicalization under profile
/// [`CANON_PROFILE_ID`] — the view-generic form of [`check_admissible`], and the
/// function that one delegates to.
///
/// Screens a composite or delta view in place, so a view can be admitted or refused
/// before anyone decides whether to materialize it.
///
/// # Errors
/// [`CanonError::ReservedVocabulary`] names the least offending `(position, iri)`.
/// Owned admission or physical refusal construction can also fail.
pub fn check_admissible_view<D: DatasetView<ReadError = Infallible>>(
    view: &D,
) -> Result<(), CanonError> {
    reserved_vocabulary(view, CanonScope::Dataset, CanonPresentation::Overlay)?
        .map_or(Ok(()), |cause| Err(CanonError::ReservedVocabulary(cause)))
}

/// The count of distinct blank nodes in `ds` (incl. blanks nested inside triple
/// terms). A cheap structural pre-reject used by [`super::compare`].
///
/// # Errors
/// Returns scratch admission or physical allocation failure without a count.
pub fn blank_count(ds: &RdfDataset) -> Result<usize, CanonError> {
    blank_count_view(ds)
}

/// The count of distinct blank nodes any [`DatasetView`] carries (incl. blanks nested
/// inside triple terms and inside composite literals) — the view-generic form of
/// [`blank_count`], and the function that one delegates to.
///
/// Label-independent by construction: it counts view ids, so two views whose blanks
/// differ only in `(label, scope)` count the same, and two sources of a composite that
/// happen to share a local label count as the two distinct nodes they are.
///
/// # Errors
/// Returns scratch admission or physical allocation failure without a count.
pub fn blank_count_view<D: DatasetView<ReadError = Infallible>>(
    view: &D,
) -> Result<usize, CanonError> {
    view.checked_read(|view| blank_count_with_stop(view, None))
        .map_err(CanonError::Read)?
}

/// Count blanks only after the complete source traversal succeeds.
///
/// # Errors
/// Returns original source, scratch admission or physical allocation failure and
/// discards the partial count.
pub fn try_blank_count_view<D: DatasetView>(view: &D) -> Result<u64, CanonError<D::ReadError>> {
    view.checked_read(|view| {
        let count = blank_count_with_stop(view, None)?;
        u64::try_from(count).map_err(|_| CanonError::CounterCapacity)
    })
    .map_err(CanonError::Read)?
}

pub(super) fn blank_count_with_stop<D: DatasetView>(
    view: &D,
    stop: Option<&dyn crate::StopSignal>,
) -> Result<usize, CanonError<D::ReadError>> {
    let reservation = view.reserve_workspace(0).map_err(CanonError::Read)?;
    rendering::ScratchGrant::new(reservation).run(|memory| {
        let mut set = crate::hash::table::HashTable::new();
        collect_components::<_, D::ReadError>(
            view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            stop,
            &mut |comp| {
                comp.try_for_each_blank(view, CanonScope::Dataset, stop, &mut |id| {
                    insert_blank(&mut set, id, memory)
                        .map(|_| ())
                        .map_err(|cause| memory.admission_mut().restore(CanonError::Storage(cause)))
                })
            },
        )?;
        let count = set.len();
        release_blank_set(set, memory)?;
        Ok(count)
    })
}

/// Which statements of a view canonicalization admits.
///
/// A scope is a SELECTION, never a rewrite: the same components are hashed and written
/// either way, so the whole-dataset and per-graph paths share one implementation and
/// cannot drift apart in their handling of the RDF 1.2 overlay.
#[derive(Clone, Copy)]
enum CanonScope<Id> {
    /// Ordinary quads after strict RDF 1.1 admission. Every IRI is data.
    Rdf11,
    /// Every quad, reifier row and annotation row the view carries, each keeping its
    /// own graph slot.
    Dataset,
    /// Only the rows whose OWN graph slot is this named graph, each emitted with the
    /// graph slot erased — see [`try_canonicalize_graph_view`].
    Graph(Id),
}

/// How the RDF 1.2 statement layer (reifiers, annotations) is EXPRESSED in the
/// component collector's output — a second axis, orthogonal to the internal
/// canonicalization scope's SELECTION axis: scope picks which rows are admitted,
/// presentation picks how an admitted statement-layer row is shaped.
///
/// Exhaustive, deliberately with NO [`Default`]: every caller states which one it
/// means, so a presentation can never be reached by omission. Public as an
/// identity/documentation vocabulary ONLY: it names the two presentations and
/// anchors their normative docs, but NO function — public or private — accepts it as
/// a parameter, so a caller never threads this enum across an API boundary INTO
/// canonicalization. That parameter-position ban stands unchanged; it does not
/// extend to the result — every [`Canonicalized`] REPORTS which presentation
/// produced it, via [`Canonicalized::presentation`], so a caller can read back
/// which one it got without having to remember which entry point it called. A
/// caller SELECTS a presentation by which entry point it calls instead: each
/// presentation gets its own explicitly-named entry points. [`try_canonicalize`],
/// [`try_canonicalize_view`], [`try_canonicalize_graph_view`] and their kin pin
/// [`Overlay`](Self::Overlay); [`try_canonicalize_flat_view`],
/// [`try_canonicalize_flat_graph_view`], [`check_admissible_flat_view`] and
/// [`try_flat_digest_view`] pin [`FlatAssertion`](Self::FlatAssertion). See
/// [`CANON_PRESENTATION_OVERLAY_ID`] / [`CANON_PRESENTATION_FLAT_ASSERTION_ID`] for
/// the stable, versioned identifiers a consumer pins for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonPresentation {
    /// The RDFC-1.0 overlay this module has always emitted: a reifier row becomes a
    /// `Component::Reifier` and an annotation row becomes a `Component::Annotation`,
    /// each rendered through the profile's reserved sentinel IRIs
    /// (`SENTINEL_REIFIES`/`SENTINEL_ANNOTATION_GRAPH`).
    Overlay,
    /// The flat assertion presentation: a reifier or annotation row lowers to an
    /// ORDINARY quad carrying its row's own real predicate id (`rdf:reifies`, or the
    /// annotation's own predicate) — no sentinel is ever minted. A lowered row whose
    /// `(s, p, o, g)` already exists as a genuine base quad is emitted exactly once
    /// (see `already_asserted`'s flat dedup law). What is ADMITTED is unchanged
    /// from [`Overlay`](Self::Overlay) — only what is EMITTED differs.
    ///
    /// **The law holds for BOTH ways a row can reach this presentation.** A row held
    /// NATIVELY (the side tables) lowers through `emit_reifier_row` /
    /// `emit_annotation_row` to a `Component::Quad` carrying a real interned
    /// predicate id. A row a base quad merely SPELLS — the overlay's own sentinel
    /// shape, recognized by `fold_sentinel_row` and read back as the same
    /// statement-layer row (module documentation, "…except the canonicalizer's OWN
    /// output") — lowers through `lower_folded_row` to the SAME ordinary shape: a
    /// reifier spelling lowers to `Component::FlatReifier` (the predicate rendered
    /// as literal text, because the view holding only the spelled quad may never have
    /// interned `rdf:reifies` at all — see `RDF_REIFIES`), and an annotation
    /// spelling lowers directly to a `Component::Quad` (its predicate slot already
    /// held a real interned id, taken straight from the spelling quad). Either way the
    /// bytes rendered are identical to the row's natively-held twin, so the two
    /// spellings co-canonicalize under this presentation exactly as they already did
    /// under [`Overlay`](Self::Overlay) — never only one of the two. The dedup law
    /// above extends accordingly: a row present as a native side-table entry, as a
    /// sentinel-spelled base quad, and as a real-predicate base quad, in any
    /// combination, is still emitted exactly once (`lower_folded_row` drops a
    /// spelled row already covered by a real-predicate base quad, and
    /// `already_native` drops one already covered by a native row).
    ///
    /// Its production consumers are [`try_canonicalize_flat_view`],
    /// [`try_canonicalize_flat_graph_view`], [`check_admissible_flat_view`] and
    /// [`try_flat_digest_view`].
    FlatAssertion,
}

/// A statement normalized to a quad shape for uniform hashing and serialization.
/// Predicate/graph slots may be a reserved sentinel IRI (the overlay rows).
///
/// Keyed on the id type of the view it was collected from, so the same component
/// machinery serves a flat dataset, a composite view and a delta view alike.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Component<Id> {
    /// A genuine dataset quad.
    Quad { s: Id, p: Id, o: Id, g: Option<Id> },
    /// A reifier binding `r <urn:purrdf:rdfc:reifies> t` in graph `g` (`None` =
    /// default graph — the graph slot then stays empty, byte-identical to the
    /// pre-graph-dimension form).
    Reifier { r: Id, t: Id, g: Option<Id> },
    /// An annotation `r p o` in the reserved annotation graph, itself scoped to graph
    /// `g` (`None` = default graph).
    Annotation { r: Id, p: Id, o: Id, g: Option<Id> },
    /// A reifier binding lowered to the [`CanonPresentation::FlatAssertion`] shape
    /// from a base quad that merely SPELLED it (the overlay's sentinel shape,
    /// recognized by [`fold_sentinel_row`]): the ordinary quad `r rdf:reifies t
    /// [g] .`, with the predicate rendered as literal text ([`RDF_REIFIES`]) rather
    /// than an interned [`TermId`], because the view holding only the spelled quad
    /// may never have interned the real `rdf:reifies` IRI at all.
    ///
    /// Renders BYTE-IDENTICALLY to the [`Component::Quad`] a natively-held reifier
    /// row lowers to via [`emit_reifier_row`] — [`write_slot`] resolves a
    /// [`Slot::Term`] IRI and writes a [`Slot::Sentinel`] literal through the exact
    /// same `<…>`-escaping call, so two slots carrying the same IRI TEXT are
    /// indistinguishable in the output regardless of which one is interned (pinned by
    /// [`tests::a_flat_reifier_slot_renders_identically_whether_interned_or_literal`]).
    /// A reifier row lowered from the NATIVE side table never takes this variant —
    /// only a base quad's spelling does — so the two paths never compete for the
    /// same output line by construction; they merely happen to render to it.
    FlatReifier { r: Id, t: Id, g: Option<Id> },
}

/// One quad slot: a dataset term, a synthetic sentinel IRI (overlay predicate) that
/// has no [`TermId`], or the annotation-overlay graph marker (the reserved annotation
/// sentinel plus the annotation's own named graph, if any).
#[derive(Clone, Copy)]
enum Slot<Id> {
    Term(Id),
    Sentinel(&'static str),
    /// The annotation overlay's graph position: the reserved annotation sentinel and,
    /// for a named-graph annotation, the graph term. `None` renders exactly as the
    /// bare sentinel (byte-identical to the default-graph form); `Some(g)` appends the
    /// real graph term so a named-graph annotation stays lossless and distinct from a
    /// genuine quad. The graph term keeps its id so a blank-node graph still
    /// participates in canonical labeling.
    AnnotationGraph(Option<Id>),
}

impl<Id: ViewTermId> Component<Id> {
    /// The four quad slots `(s, p, o, g)` of this component in canonical shape.
    fn slots(self) -> (Slot<Id>, Slot<Id>, Slot<Id>, Option<Slot<Id>>) {
        match self {
            Self::Quad { s, p, o, g } => (
                Slot::Term(s),
                Slot::Term(p),
                Slot::Term(o),
                g.map(Slot::Term),
            ),
            Self::Reifier { r, t, g } => (
                Slot::Term(r),
                Slot::Sentinel(SENTINEL_REIFIES),
                Slot::Term(t),
                // The reifier's graph reuses the (previously always-empty) graph slot,
                // so a default-graph reifier (`g == None`) is byte-identical to before.
                g.map(Slot::Term),
            ),
            Self::Annotation { r, p, o, g } => (
                Slot::Term(r),
                Slot::Term(p),
                Slot::Term(o),
                Some(Slot::AnnotationGraph(g)),
            ),
            Self::FlatReifier { r, t, g } => (
                Slot::Term(r),
                Slot::Sentinel(RDF_REIFIES),
                Slot::Term(t),
                g.map(Slot::Term),
            ),
        }
    }

    fn try_for_each_blank<D: DatasetView<Id = Id>>(
        self,
        ds: &D,
        scope: CanonScope<Id>,
        stop: Option<&dyn crate::StopSignal>,
        f: &mut impl FnMut(Id) -> Result<(), CanonError<D::ReadError>>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let (s, p, o, g) = self.slots();
        for slot in [Some(s), Some(p), Some(o), g].into_iter().flatten() {
            match slot {
                Slot::Term(id) | Slot::AnnotationGraph(Some(id)) => {
                    if matches!(scope, CanonScope::Rdf11) {
                        // Strict admission excludes triple terms. RDF 1.1
                        // treats every datatype's lexical form as opaque.
                        check_stop(stop).map_err(CanonError::with_read_error)?;
                        if matches!(
                            ds.resolve(id).map_err(CanonError::Read)?.term(),
                            TermRef::Blank { .. }
                        ) {
                            f(id)?;
                        }
                    } else {
                        blanks_in_term(ds, id, stop, f)?;
                    }
                }
                Slot::Sentinel(_) | Slot::AnnotationGraph(None) => {}
            }
        }
        Ok(())
    }
}

/// Invoke `f` for every blank id reachable at `id` — through triple terms, and
/// into the lexical form of a composite (`cdt:List` / `cdt:Map`) literal.
///
/// A blank node embedded in a composite literal is a blank node OF THE GRAPH
/// (see [`crate::cdt_blank`]), so it must participate in canonical labeling like
/// any other. Leaving it out would make two datasets that differ only by a
/// consistent renaming of such a node canonicalize differently, and would let
/// [`canonical_relabel`] emit a dangling label.
///
/// The walk uses [`try_fold_term_with_memory`]'s work list: a triple term's subject,
/// predicate and object are visited in that order, each fully before the next,
/// and `f` fires for each blank as the walk reaches it.
fn blanks_in_term<D: DatasetView>(
    ds: &D,
    id: D::Id,
    stop: Option<&dyn crate::StopSignal>,
    f: &mut impl FnMut(D::Id) -> Result<(), CanonError<D::ReadError>>,
) -> Result<(), CanonError<D::ReadError>> {
    let reservation = ds.reserve_workspace(0).map_err(CanonError::Read)?;
    rendering::ScratchGrant::new(reservation).run(|memory| {
        try_fold_term_with_memory(
            ds,
            id,
            |id, term, memory| {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                match term {
                    TermRef::Blank { .. } => f(id)?,
                    TermRef::Literal {
                        lexical, datatype, ..
                    } => {
                        let ids = composite_blanks(ds, lexical, datatype, memory)?;
                        let result = (|| {
                            for &id in &ids {
                                check_stop(stop).map_err(CanonError::with_read_error)?;
                                f(id)?;
                            }
                            Ok(())
                        })();
                        let released = memory.release_vec(ids).map_err(CanonError::Storage);
                        result.and(released)?;
                    }
                    TermRef::Iri(_) | TermRef::Triple { .. } => {}
                }
                Ok(())
            },
            |_, (), (), (), _| check_stop(stop).map_err(CanonError::with_read_error),
            CanonError::Read,
            |(), _| {},
            |cause, _| CanonError::Storage(cause),
            memory,
        )
    })
}

/// The view ids of the blank nodes a composite literal's lexical form names,
/// in occurrence order and deduplicated.
///
/// Empty unless `datatype` is one of the two composite IRIs, so an ordinary
/// literal costs one datatype resolve and two string comparisons.
///
/// Every `(label, scope)` a composite literal names was interned when the
/// literal was
/// ([`intern_literal`](super::builder::RdfDatasetBuilder::intern_literal) does
/// it), so the lookup normally succeeds; a pair the view does not hold names
/// no node of this graph and is skipped rather than fabricated.
///
/// The lookup goes through [`DatasetView::term_id_by_value`], which resolves WITHOUT
/// minting — the same non-minting resolve the flat path's `term_id_by_blank` performs,
/// so an embedded pair naming no node stays absent rather than becoming one.
fn composite_blanks<D: DatasetView, S: Admission + ?Sized>(
    ds: &D,
    lexical: &str,
    datatype: D::Id,
    memory: &mut Memory<'_, S>,
) -> Result<Vec<D::Id>, purrdf_lex::allocation::StorageError> {
    let Some(guard) = ds.resolve_if_ready(datatype) else {
        return Ok(Vec::new());
    };
    let TermRef::Iri(iri) = guard.term() else {
        return Ok(Vec::new());
    };
    if !crate::cdt_blank::is_cdt_datatype(iri) {
        return Ok(Vec::new());
    }
    let mut seen = crate::hash::table::HashTable::new();
    let mut ids = Vec::new();
    let mut blanks = crate::cdt_blank::cdt_embedded_blanks_with_memory(lexical, iri, memory)?;
    for (label, scope) in &mut blanks {
        let lookup = TermValue::Blank {
            label: std::mem::take(label),
            scope: *scope,
        };
        let id = ds.term_id_if_ready(&lookup);
        let TermValue::Blank { label, .. } = lookup else {
            // `lookup` is the `Blank` built above and was only borrowed since.
            unreachable!("the blank lookup was constructed above")
        };
        memory.release_string(label)?;
        if let Some(id) = id
            && insert_blank(&mut seen, id, memory)?
        {
            memory.push(&mut ids, id)?;
        }
    }
    memory.release_vec(blanks)?;
    release_blank_set(seen, memory)?;
    Ok(ids)
}

/// Preserve first occurrence order while using the native admitted hash table.
fn insert_blank<Id: ViewTermId, S: Admission + ?Sized>(
    seen: &mut crate::hash::table::HashTable<Id>,
    id: Id,
    memory: &mut Memory<'_, S>,
) -> Result<bool, purrdf_lex::allocation::StorageError> {
    use purrdf_lex::allocation::StorageError;
    let hash = crate::hash::hash_of(&id);
    if seen.find(hash, |candidate| *candidate == id).is_some() {
        return Ok(false);
    }
    let required = seen
        .len()
        .checked_add(1)
        .ok_or(StorageError::SizeOverflow)?;
    crate::hash::reserve_table_with_memory(seen, required, crate::hash::hash_of, memory)?;
    seen.insert_unique(hash, id, crate::hash::hash_of);
    Ok(true)
}

fn release_blank_set<Id, S: Admission + ?Sized>(
    seen: crate::hash::table::HashTable<Id>,
    memory: &mut Memory<'_, S>,
) -> Result<(), purrdf_lex::allocation::StorageError> {
    let bytes = crate::hash::hash_table_retained_bound(&seen)
        .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
    drop(seen);
    memory.release_bytes(bytes)
}

/// The ids, in ONE view's own id space, of the overlay's two sentinel IRIs.
///
/// Looked up once per component sweep and compared by id afterwards, so a view that
/// interns neither — every dataset that has never been through a canonical document —
/// pays two value resolves for the whole sweep and nothing at all per quad. A view
/// that does intern one pays one `Option` comparison per quad, and the quad's terms
/// are resolved only once that comparison has already matched.
#[derive(Clone, Copy)]
struct Sentinels<Id> {
    /// The id of `urn:purrdf:rdfc:reifies`, if this view interns it.
    reifies: Option<Id>,
    /// The id of `urn:purrdf:rdfc:annotation`, if this view interns it.
    annotation: Option<Id>,
}

impl<Id: ViewTermId> Sentinels<Id> {
    /// Resolve both sentinels against `ds` WITHOUT minting — the same non-minting
    /// resolve [`graph_scope`] performs, and with the same consequence: an IRI the
    /// view interns nowhere names no term of it, so no quad can carry it and no quad
    /// can be in a folded shape.
    ///
    /// A view that somehow held one IRI under two ids would fold only the id this
    /// resolve names; the other would reach the admissibility sweep, which compares
    /// IRIs by VALUE, and be refused. That failure direction is the safe one — a
    /// missed fold refuses, it never admits a second spelling.
    fn of<D: DatasetView<Id = Id>>(ds: &D) -> Self {
        Self {
            reifies: ds.term_id_if_ready(&TermValue::iri(SENTINEL_REIFIES)),
            annotation: ds.term_id_if_ready(&TermValue::iri(SENTINEL_ANNOTATION_GRAPH)),
        }
    }
}

/// Whether `id` resolves to a term legal in an ASSERTED subject position — an IRI or
/// a blank node.
///
/// The quad subject and the statement layer's reifier slot carry the same rule at
/// freeze time (`require_subject`), so on a frozen dataset it holds already;
/// it is checked anyway because the fold's whole safety argument is that the shape it
/// recognizes is EXACTLY the shape the lowering emits, and a shape test that assumes
/// away one of its conjuncts is not exact.
fn is_asserted_subject<D: DatasetView>(ds: &D, id: D::Id) -> bool {
    ds.with_term(id, |term| {
        matches!(term, TermRef::Iri(_) | TermRef::Blank { .. })
    })
    .unwrap_or(false)
}

/// The statement-layer row a base quad SPELLS when it is in exactly the shape this
/// module's own lowering emits, or `None` when it is an ordinary quad.
///
/// This is the ingestion half of the overlay: [`Component::slots`] writes a reifier
/// out as `r <…:reifies> t [g]` and a default-graph annotation as `r p o <…:annotation>`,
/// and this reads those two shapes back. The two are inverses by construction, which
/// is what makes canonicalization idempotent over its own output.
///
/// `q.g` is the graph slot the scope will EMIT, not necessarily the one the quad
/// stores: under [`CanonScope::Graph`] the slot is erased before the fold sees it, so
/// canonicalizing the graph literally named `<urn:purrdf:rdfc:annotation>` keeps
/// behaving as it always has (the name is erased, so nothing is folded and nothing is
/// refused) rather than acquiring a meaning from a name the caller chose.
fn fold_sentinel_row<D: DatasetView>(
    ds: &D,
    sentinels: Sentinels<D::Id>,
    q: QuadIds<D::Id>,
) -> Option<Component<D::Id>> {
    if sentinels.reifies == Some(q.p) {
        return (is_asserted_subject(ds, q.s)
            && ds
                .with_term(q.o, |term| matches!(term, TermRef::Triple { .. }))
                .unwrap_or(false))
        .then_some(Component::Reifier {
            r: q.s,
            t: q.o,
            g: q.g,
        });
    }
    if let Some(annotation) = sentinels.annotation
        && q.g == Some(annotation)
    {
        return (is_asserted_subject(ds, q.s)
            && ds
                .with_term(q.p, |term| matches!(term, TermRef::Iri(_)))
                .unwrap_or(false))
        .then_some(Component::Annotation {
            r: q.s,
            p: q.p,
            o: q.o,
            // The lowering spends the graph slot on the sentinel itself, so the
            // shape it emits is the DEFAULT-graph annotation and nothing else; a
            // named-graph annotation lowers to a five-token line no quad can hold.
            g: None,
        });
    }
    None
}

/// Whether `scope` already admits `folded` from the view's OWN side tables.
///
/// A dataset may carry one statement-layer row both natively and as the quad that
/// spells it. The fold's claim is that those are the same row, so the canonical form
/// must hold it once: the duplicate spelling is dropped here rather than counted
/// twice. Dropping (rather than, say, refusing the pair) is what keeps the claim
/// symmetric — a dataset and the same dataset with one row spelled twice are the same
/// content, hence the same bytes.
///
/// Only reached when a fold actually fired, so a view carrying no sentinel-shaped quad
/// never walks a side table here.
fn already_native<D: DatasetView>(
    ds: &D,
    scope: CanonScope<D::Id>,
    folded: Component<D::Id>,
) -> bool {
    match folded {
        Component::Reifier { r, t, g } => ds
            .reifier_quads()
            .any(|row| row.s == r && row.o == t && scope_emits(scope, row.g, g)),
        Component::Annotation { r, p, o, g } => ds
            .annotation_quads()
            .any(|row| row.s == r && row.p == p && row.o == o && scope_emits(scope, row.g, g)),
        // The fold never produces either of these directly: a quad is what it
        // declines to fold, and `FlatReifier` is produced only by `lower_folded_row`,
        // AFTER this check has already run on the `Reifier` it lowers.
        Component::Quad { .. } | Component::FlatReifier { .. } => false,
    }
}

/// Whether a side-table row whose OWN graph slot is `row` is admitted by `scope` and
/// emitted with the graph slot `emitted` — the comparison [`already_native`] needs,
/// stated once so the two scopes cannot drift apart in it.
fn scope_emits<Id: ViewTermId>(
    scope: CanonScope<Id>,
    row: Option<Id>,
    emitted: Option<Id>,
) -> bool {
    match scope {
        CanonScope::Dataset | CanonScope::Rdf11 => row == emitted,
        CanonScope::Graph(graph) => emitted.is_none() && row == Some(graph),
    }
}

/// The component a base quad contributes under `scope`/`presentation` — itself, the
/// statement-layer row it spells (shaped for `presentation`), or nothing at all when
/// it spells a row already covered elsewhere (natively, under [`already_native`], or
/// — under [`CanonPresentation::FlatAssertion`] only — by a genuine real-predicate
/// base quad, under [`lower_folded_row`]).
///
/// `graph_probe` is the row's OWN graph, stated as a pattern, for
/// [`lower_folded_row`]'s real-predicate dedup probe — passed separately from `q.g`
/// because under [`CanonScope::Graph`] the caller has already ERASED `q.g` to `None`
/// (the scope's emission rule) before this function ever sees it, while the probe
/// must still name the scope's actual graph. See [`collect_components`]'s two call
/// sites, which mirror exactly how [`emit_reifier_row`]/[`emit_annotation_row`]
/// already split `graph_probe` from `emitted_g` for the same reason.
fn base_quad_component<D: DatasetView>(
    ds: &D,
    scope: CanonScope<D::Id>,
    presentation: CanonPresentation,
    graph_probe: GraphMatch<D::Id>,
    sentinels: Sentinels<D::Id>,
    q: QuadIds<D::Id>,
) -> Option<Component<D::Id>> {
    let Some(folded) = fold_sentinel_row(ds, sentinels, q) else {
        return Some(Component::Quad {
            s: q.s,
            p: q.p,
            o: q.o,
            g: q.g,
        });
    };
    if already_native(ds, scope, folded) {
        return None;
    }
    match presentation {
        CanonPresentation::Overlay => Some(folded),
        CanonPresentation::FlatAssertion => lower_folded_row(ds, graph_probe, folded),
    }
}

/// Lower a statement-layer row [`fold_sentinel_row`] recognized from a base quad's
/// overlay-sentinel spelling to the ordinary shape [`CanonPresentation::FlatAssertion`]
/// emits for it — or `None` when a genuine real-predicate base quad ALREADY asserts
/// the same `(s, p, o, g)`, so THAT quad (visited separately by
/// [`collect_components`]'s own `ds.quads()`/pattern walk, and never itself folded,
/// since its predicate is the real one, not the sentinel) is the row's sole emitter.
///
/// This is the FLAT-presentation half of the dedup law [`already_native`] states for
/// the overlay: a row may be spelled as a native side-table entry, as a
/// sentinel-spelled base quad, and/or as a real-predicate base quad, in any
/// combination, and must be emitted exactly once. `already_native` (checked by the
/// caller before this function runs) covers the native-row combinations; this
/// function covers the one combination that is possible only between two base
/// quads, which `already_native` cannot see because neither side of it is a
/// side-table row.
///
/// A reifier row's real predicate is looked up WITHOUT minting
/// ([`DatasetView::term_id_by_value`]): a view that never interned `rdf:reifies` can
/// hold no real-predicate base quad naming it, so the probe is skipped rather than
/// forced, and the row lowers straight to [`Component::FlatReifier`]. An annotation
/// row's predicate is already a real interned id — it came straight from the
/// spelling quad's own predicate slot, never from a sentinel — so no lookup is
/// needed there at all.
fn lower_folded_row<D: DatasetView>(
    ds: &D,
    graph_probe: GraphMatch<D::Id>,
    folded: Component<D::Id>,
) -> Option<Component<D::Id>> {
    match folded {
        Component::Reifier { r, t, g } => {
            let dup = ds
                .term_id_if_ready(&TermValue::iri(RDF_REIFIES))
                .is_some_and(|p| already_asserted(ds, graph_probe, r, p, t));
            (!dup).then_some(Component::FlatReifier { r, t, g })
        }
        Component::Annotation { r, p, o, g } => {
            // NOT `graph_probe`: for the annotation fold the sentinel occupies the
            // quad's OWN graph slot, so `graph_probe` names that sentinel graph —
            // matching the spelling quad against itself. The row the fold denotes is
            // always the DEFAULT-graph annotation (`fold_sentinel_row` hard-codes
            // `g: None`), so the real-predicate counterpart this checks against must
            // be probed in the default graph, unconditionally.
            let dup = already_asserted(ds, GraphMatch::Default, r, p, o);
            (!dup).then_some(Component::Quad { s: r, p, o, g })
        }
        // `fold_sentinel_row` never constructs either of these; only `Reifier` and
        // `Annotation` are foldable shapes. Its constructors are the two arms
        // above, in this module, so no view can supply another shape.
        Component::Quad { .. } | Component::FlatReifier { .. } => {
            unreachable!("fold_sentinel_row never produces this shape")
        }
    }
}

/// Drive `f` over every [`Component`] the `scope` admits (quads, reifiers,
/// annotations), read straight off the view's accessors.
///
/// The RDF 1.2 rows come from [`DatasetView::reifier_quads`] /
/// [`DatasetView::annotation_quads`], the virtual-quad shape of the side tables:
/// `(reifier, rdf:reifies, triple-term, graph)` and `(reifier, predicate, object,
/// graph)`. For [`RdfDataset`] those yield exactly the rows, in exactly the order, that
/// its `reifiers_with_graph` / `annotations_with_graph` tables hold — which is what
/// makes the flat wrappers byte-identical to the pre-seam implementation.
///
/// Under [`CanonScope::Graph`] the selection is a [`GraphMatch::Named`] pattern probe
/// for the base quads and the side tables' own graph slots for the overlay rows, and
/// every admitted component is emitted with its graph slot ERASED — the projection's
/// rule, applied without building a projection.
///
/// This is also where a base quad that SPELLS a statement-layer row is folded back
/// into one ([`base_quad_component`]). Placing the fold here rather than at an entry
/// point is what makes it reach everything: the flat wrappers, the view-generic entry
/// points, the per-graph scope, the admissibility sweep and the blank sweep all read
/// the dataset through this one function, so none of them can disagree about what the
/// input contains.
fn collect_components<D: DatasetView, E>(
    ds: &D,
    scope: CanonScope<D::Id>,
    presentation: CanonPresentation,
    stop: Option<&dyn crate::StopSignal>,
    f: &mut impl FnMut(Component<D::Id>) -> Result<(), CanonError<E>>,
) -> Result<(), CanonError<E>> {
    check_stop(stop).map_err(CanonError::with_read_error)?;
    collect_components_after_stop(ds, scope, presentation, stop, f)
}

/// The caller has performed the initial stop checkpoint.
fn collect_components_after_stop<D: DatasetView, E>(
    ds: &D,
    scope: CanonScope<D::Id>,
    presentation: CanonPresentation,
    stop: Option<&dyn crate::StopSignal>,
    f: &mut impl FnMut(Component<D::Id>) -> Result<(), CanonError<E>>,
) -> Result<(), CanonError<E>> {
    let sentinels = Sentinels::of(ds);
    match scope {
        CanonScope::Rdf11 => {
            for q in ds.quads() {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                f(Component::Quad {
                    s: q.s,
                    p: q.p,
                    o: q.o,
                    g: q.g,
                })?;
            }
        }
        CanonScope::Dataset => {
            for q in ds.quads() {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                let graph_probe = graph_match_of(q.g);
                if let Some(comp) =
                    base_quad_component(ds, scope, presentation, graph_probe, sentinels, q)
                {
                    f(comp)?;
                }
            }
            for q in ds.reifier_quads() {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                emit_reifier_row(ds, presentation, graph_match_of(q.g), q, q.g, f)?;
            }
            for q in ds.annotation_quads() {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                emit_annotation_row(ds, presentation, graph_match_of(q.g), q, q.g, f)?;
            }
        }
        CanonScope::Graph(graph) => {
            for q in ds.quads_for_pattern(None, None, None, GraphMatch::Named(graph)) {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                // The graph slot is erased FIRST, so the fold reads the quad as this
                // scope will emit it (see [`fold_sentinel_row`]) — but the dedup probe
                // still needs the scope's ACTUAL graph, so it is passed separately
                // rather than derived from the erased slot (see
                // [`base_quad_component`]'s doc comment).
                let q = QuadIds { g: None, ..q };
                if let Some(comp) = base_quad_component(
                    ds,
                    scope,
                    presentation,
                    GraphMatch::Named(graph),
                    sentinels,
                    q,
                ) {
                    f(comp)?;
                }
            }
            for q in ds.reifier_quads().filter(|q| q.g == Some(graph)) {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                emit_reifier_row(ds, presentation, GraphMatch::Named(graph), q, None, f)?;
            }
            for q in ds.annotation_quads().filter(|q| q.g == Some(graph)) {
                check_stop(stop).map_err(CanonError::with_read_error)?;
                emit_annotation_row(ds, presentation, GraphMatch::Named(graph), q, None, f)?;
            }
        }
    }
    check_stop(stop).map_err(CanonError::with_read_error)
}

/// The [`GraphMatch`] naming exactly the quads whose graph slot is `g` — [`Default`]
/// (the default graph) for `None`, [`Named`] for `Some`. The lookup
/// [`already_asserted`]'s dedup probe needs to state a reifier/annotation row's OWN
/// graph slot as a pattern, once, rather than at every call site.
///
/// [`Default`]: GraphMatch::Default
/// [`Named`]: GraphMatch::Named
fn graph_match_of<Id: ViewTermId>(g: Option<Id>) -> GraphMatch<Id> {
    g.map_or(GraphMatch::Default, GraphMatch::Named)
}

/// Whether the view's OWN base quads already assert `(s, p, o)` in `graph_probe` —
/// the [`CanonPresentation::FlatAssertion`] dedup law's test: a side-table row lowered
/// to an ordinary [`Component::Quad`] must not be emitted a second time when a genuine
/// base quad already spells the same `(s, p, o, g)`.
///
/// Checked AT THE ID LEVEL against [`DatasetView::quads_for_pattern`] — never against
/// rendered/serialized text — so a duplicate never reaches [`CanonState`]'s incident
/// map in the first place; a component that never exists cannot perturb a first-degree
/// hash the way a component built and only deduplicated at the text layer could.
///
/// Cost: one `quads_for_pattern` probe per statement-layer row, on each of the
/// canonicalizer's component-collection passes. Every in-tree view answers the
/// probe through an index; a third-party [`DatasetView`] that leaves
/// `quads_for_pattern` on its default full-scan body pays
/// O(statement rows × quads) per pass here, and should override it before
/// putting large statement-bearing datasets through the flat presentation.
fn already_asserted<D: DatasetView>(
    ds: &D,
    graph_probe: GraphMatch<D::Id>,
    s: D::Id,
    p: D::Id,
    o: D::Id,
) -> bool {
    ds.quads_for_pattern(Some(s), Some(p), Some(o), graph_probe)
        .next()
        .is_some()
}

/// Emit one reifier side-table virtual quad `q` (from
/// [`DatasetView::reifier_quads`]) under `presentation`: the
/// [`CanonPresentation::Overlay`] sentinel shape ([`Component::Reifier`]), or under
/// [`CanonPresentation::FlatAssertion`] the ordinary quad `(q.s, q.p, q.o,
/// emitted_g)` — `q.p` is already the row's real `rdf:reifies` id, so nothing is
/// resolved or minted here. Dropped instead when [`already_asserted`] finds a base
/// quad already spelling it (the flat dedup law).
fn emit_reifier_row<D: DatasetView, E>(
    ds: &D,
    presentation: CanonPresentation,
    graph_probe: GraphMatch<D::Id>,
    q: QuadIds<D::Id>,
    emitted_g: Option<D::Id>,
    f: &mut impl FnMut(Component<D::Id>) -> Result<(), CanonError<E>>,
) -> Result<(), CanonError<E>> {
    match presentation {
        CanonPresentation::Overlay => f(Component::Reifier {
            r: q.s,
            t: q.o,
            g: emitted_g,
        }),
        CanonPresentation::FlatAssertion => {
            if !already_asserted(ds, graph_probe, q.s, q.p, q.o) {
                f(Component::Quad {
                    s: q.s,
                    p: q.p,
                    o: q.o,
                    g: emitted_g,
                })?;
            }
            Ok(())
        }
    }
}

/// Emit one annotation side-table virtual quad `q` (from
/// [`DatasetView::annotation_quads`]) under `presentation`: the
/// [`CanonPresentation::Overlay`] sentinel shape ([`Component::Annotation`]), or under
/// [`CanonPresentation::FlatAssertion`] the ordinary quad `(q.s, q.p, q.o,
/// emitted_g)` the row's own real predicate id already names. Dropped instead when
/// [`already_asserted`] finds a base quad already spelling it (the flat dedup law).
fn emit_annotation_row<D: DatasetView, E>(
    ds: &D,
    presentation: CanonPresentation,
    graph_probe: GraphMatch<D::Id>,
    q: QuadIds<D::Id>,
    emitted_g: Option<D::Id>,
    f: &mut impl FnMut(Component<D::Id>) -> Result<(), CanonError<E>>,
) -> Result<(), CanonError<E>> {
    match presentation {
        CanonPresentation::Overlay => f(Component::Annotation {
            r: q.s,
            p: q.p,
            o: q.o,
            g: emitted_g,
        }),
        CanonPresentation::FlatAssertion => {
            if !already_asserted(ds, graph_probe, q.s, q.p, q.o) {
                f(Component::Quad {
                    s: q.s,
                    p: q.p,
                    o: q.o,
                    g: emitted_g,
                })?;
            }
            Ok(())
        }
    }
}

/// How a blank renders during serialization.
#[derive(Clone, Copy)]
enum BlankRender<'a, Id> {
    /// Hash First Degree Quads (§4.6): the focus blank → `_:a`, every other → `_:z`.
    FirstDegree { focus: Id },
    /// Final output (§4.4 step 7): each blank → its issued `_:c14nN` label.
    Canonical { issuer: &'a IdIssuer<Id> },
}

impl<'a, Id: ViewTermId> BlankRender<'a, Id> {
    /// The `_:`-less label a blank renders to under this strategy. Borrowed: the
    /// first-degree labels are static and the canonical ones live in the issuer,
    /// so no `String` is minted per blank occurrence written.
    ///
    /// `None` only under canonical rendering of a blank the search never issued,
    /// which a source that presents the same dataset for the whole run cannot
    /// produce; callers refuse it as [`CanonError::SourceInconsistent`].
    fn label(self, id: Id) -> Option<&'a str> {
        match self {
            BlankRender::FirstDegree { focus } => Some(if id == focus { "a" } else { "z" }),
            BlankRender::Canonical { issuer } => issuer.issued_for(id),
        }
    }
}

/// The RDFC-1.0 "identifier issuer": mints prefixed ids (`c14n0`, `b0`, …) in a
/// stable order. Memo replay uses the canonical and temporary issuance orders.
struct IdIssuer<Id> {
    prefix: &'static str,
    source_admitted: bool,
    issued: FastMap<Id, usize>,
    map_bytes: usize,
    text: String,
    order: Vec<Id>,
}

#[derive(Clone, Copy)]
struct IssuerPrefix {
    count: usize,
    bytes: usize,
}

type IssuedHash<Id> = (HashHex, IdIssuer<Id>);

impl<Id: ViewTermId> IdIssuer<Id> {
    fn new(prefix: &'static str, source_admitted: bool) -> Self {
        Self {
            prefix,
            source_admitted,
            issued: FastMap::default(),
            map_bytes: 0,
            text: String::new(),
            order: Vec::new(),
        }
    }

    /// Canonical issuance assigns every ordinal below count exactly once.
    fn reserve_complete<S: Admission + ?Sized>(
        &mut self,
        count: usize,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        if self.source_admitted {
            self.reserve_complete_in(count, memory)
        } else {
            let mut resident = purrdf_lex::allocation::Resident;
            let mut local = Memory::resume(&mut resident, self.retained_bytes()?);
            self.reserve_complete_in(count, &mut local)
        }
    }

    fn reserve_complete_in<S: Admission + ?Sized>(
        &mut self,
        count: usize,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        use purrdf_lex::allocation::StorageError;

        let mut bytes = count
            .checked_mul(self.prefix.len() + 1)
            .ok_or(StorageError::SizeOverflow)?;
        // Each crossed power of ten costs all remaining labels one extra digit.
        let mut boundary = 10_usize;
        while boundary < count {
            bytes = bytes
                .checked_add(count - boundary)
                .ok_or(StorageError::SizeOverflow)?;
            let Some(next) = boundary.checked_mul(10) else {
                break;
            };
            boundary = next;
        }
        reserve_map_with_retained_memory(&mut self.issued, &mut self.map_bytes, count, memory)?;
        memory.reserve(&mut self.order, count)?;
        memory.reserve_string(&mut self.text, bytes)
    }

    fn retained_bytes(&self) -> Result<usize, purrdf_lex::allocation::StorageError> {
        self.order
            .capacity()
            .checked_mul(size_of::<Id>())
            .and_then(|bytes| bytes.checked_add(self.text.capacity()))
            .and_then(|bytes| bytes.checked_add(self.map_bytes))
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)
    }

    /// Issue (or return the already-issued) id for `b`.
    fn issue<S: Admission + ?Sized>(
        &mut self,
        b: Id,
        memory: &mut Memory<'_, S>,
    ) -> Result<&str, purrdf_lex::allocation::StorageError> {
        if let Some(&start) = self.issued.get(&b) {
            return Ok(&self.text[Self::label_range(self.prefix, &self.text, start)]);
        }
        if self.source_admitted {
            self.issue_in(b, memory)
        } else {
            let mut resident = purrdf_lex::allocation::Resident;
            let mut local = Memory::resume(&mut resident, self.retained_bytes()?);
            self.issue_in(b, &mut local)
        }
    }

    fn issue_in<S: Admission + ?Sized>(
        &mut self,
        b: Id,
        memory: &mut Memory<'_, S>,
    ) -> Result<&str, purrdf_lex::allocation::StorageError> {
        let next = self.issued.len();
        let required = next
            .checked_add(1)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        // A rewind can change the table's insertion headroom without changing
        // its live allocation. Reserve against the retained physical charge.
        reserve_map_with_retained_memory(&mut self.issued, &mut self.map_bytes, required, memory)?;
        memory.reserve_for_push(&mut self.order)?;
        let start = self.text.len();
        if let Err(error) = memory.append_text(&mut self.text, |out| {
            out.push_str(self.prefix);
            // Decimal formatting cannot fail independently of the admitted sink.
            let _ = write!(out, "{next}");
        }) {
            self.text.truncate(start);
            return Err(error);
        }
        self.order.push(b);
        self.issued.insert(b, start);
        Ok(&self.text[start..])
    }

    fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        if !self.source_admitted {
            return Ok(());
        }
        let bytes = self.retained_bytes()?;
        drop(self);
        memory.release_bytes(bytes)
    }

    fn issued_for(&self, b: Id) -> Option<&str> {
        self.issued
            .get(&b)
            .map(|&start| &self.text[Self::label_range(self.prefix, &self.text, start)])
    }

    /// A label ends at the first non-digit after its prefix, or at EOF.
    /// Both fixed prefixes begin with a letter, so only the current label's
    /// digits are inspected, not the remainder of the arena.
    fn label_range(prefix: &str, text: &str, start: usize) -> std::ops::Range<usize> {
        let digits = start + prefix.len();
        let end = text.as_bytes()[digits..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map_or(text.len(), |offset| digits + offset);
        start..end
    }

    fn has(&self, b: Id) -> bool {
        self.issued.contains_key(&b)
    }

    fn prefix(&self) -> IssuerPrefix {
        IssuerPrefix {
            count: self.order.len(),
            bytes: self.text.len(),
        }
    }

    fn has_before(&self, b: Id, prefix: IssuerPrefix) -> bool {
        self.issued
            .get(&b)
            .is_some_and(|&start| start < prefix.bytes)
    }

    fn rewind(&mut self, prefix: IssuerPrefix) {
        for id in self.order.drain(prefix.count..) {
            self.issued.remove(&id);
        }
        self.text.truncate(prefix.bytes);
    }

    /// The blanks in issuance order.
    fn order(&self) -> &[Id] {
        &self.order
    }
}

/// One suspended n-degree invocation. Child results resume its current path;
/// none of these owners recursively contains another frame.
struct NDegreeFrame<Id> {
    identifier: Id,
    entry_count: usize,
    related: RelatedGroups<Id>,
    data: String,
    group: Option<NDegreeGroup<Id>>,
}

struct NDegreeGroup<Id> {
    permutations: Permutations<Id>,
    fresh_distinct: bool,
    prefix: IssuerPrefix,
    chosen_path: Option<String>,
    chosen_suffix: Vec<Id>,
    candidate: Option<NDegreeCandidate<Id>>,
    /// The path and recursion buffers of the permutation not being tried. A
    /// group grows each to its largest permutation once and reuses it, so a
    /// permutation attempt allocates nothing after the first.
    spare: Spare<Id>,
}

impl<Id> NDegreeGroup<Id> {
    /// Return the buffers of a permutation that lost, or was pruned.
    fn recycle(&mut self, candidate: NDegreeCandidate<Id>) {
        self.spare.recycle(candidate.path, candidate.recursion);
    }
}

/// Per-run canonicalization state over ONE view.
///
/// Generic over `D: DatasetView` and keyed on `D::Id`: the working tables below are
/// scratch, and the view itself is read in place — no [`RdfDataset`] is built here for
/// any view, including the composite and delta ones.
struct CanonState<'a, D: DatasetView> {
    ds: &'a D,
    /// Which statements of `ds` this run admits.
    scope: CanonScope<D::Id>,
    /// How this run's statement-layer rows are expressed — see [`CanonPresentation`].
    presentation: CanonPresentation,
    /// Every blank, in ascending id order (the deterministic reference set).
    blanks: Vec<D::Id>,
    /// First-degree hash (§4.6) of each blank, computed once.
    // Same ascending blank-ID order as `blanks`. Live only during search.
    first_degree: Vec<HashHex>,
    /// The durable canonical issuer.
    canonical: IdIssuer<D::Id>,
    /// The hash algorithm for this run (RDFC-1.0 §3).
    hash: CanonHash,
    /// The caller-owned run's exact policy and measured charges.
    run: &'a SearchRun<'a>,
    /// One caller signal shared with the operation using this identity.
    stop: Option<&'a dyn crate::StopSignal>,
}

/// Related-ID multiplicity in the already-built group at a search refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcGroupStats {
    /// Related-ID occurrences, including repeated occurrences of the same ID.
    pub occurrences: usize,
    /// Distinct related IDs among those occurrences.
    pub distinct: usize,
}

impl RdfcGroupStats {
    /// Inspect terminal failed state without allocating or reading the source.
    fn at_refusal<Id: Ord>(items: &mut [Id]) -> Self {
        items.sort_unstable();
        Self {
            occurrences: items.len(),
            distinct: usize::from(!items.is_empty())
                + items.windows(2).filter(|pair| pair[0] != pair[1]).count(),
        }
    }
}

impl purrdf_hash::error::StructuredError for RdfcGroupStats {
    purrdf_hash::error_visit! {
        @record self { occurrences, distinct } => "rdfc-related-group" {
            "occurrences" => Unsigned(self.occurrences as u128),
            "distinct" => Unsigned(self.distinct as u128),
        }
    }
}

/// The attempted search step that reached a finite caller ceiling.
///
/// Blank ordinals index this run's sorted collected blank IDs. They are neither
/// canonical labels nor source-document provenance, and need not agree across
/// different input views. Depth is zero at the root. Group statistics inspect
/// only an already-built group; a refused child has not built its own group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdfcSearchContext {
    /// Initial frame entry: no related group has been built.
    InitialFrame {
        /// Root blank ordinal; also the attempted frame at depth zero.
        root_ordinal: usize,
    },
    /// Child frame entry, attributed to its calling parent's active group.
    ChildFrame {
        /// Root blank ordinal for this n-degree invocation.
        root_ordinal: usize,
        /// Attempted child blank ordinal.
        frame_ordinal: usize,
        /// Attempted child's depth below the root.
        depth: usize,
        /// The calling parent's group, not an unbuilt child group.
        parent_group: RdfcGroupStats,
    },
    /// Permutation attempt in the current frame's active group.
    Permutation {
        /// Root blank ordinal for this n-degree invocation.
        root_ordinal: usize,
        /// Current frame's blank ordinal.
        frame_ordinal: usize,
        /// Current frame's depth below the root.
        depth: usize,
        /// The current frame's active group.
        group: RdfcGroupStats,
    },
}

impl purrdf_hash::error::StructuredError for RdfcSearchContext {
    purrdf_hash::error_visit! {
        InitialFrame { root_ordinal } => "rdfc-initial-frame" {
            "root_ordinal" => Unsigned(*root_ordinal as u128),
            "frame_ordinal" => Unsigned(*root_ordinal as u128),
            "depth" => Unsigned(0),
            "related_group" => Absent,
        },
        ChildFrame { root_ordinal, frame_ordinal, depth, parent_group } => "rdfc-child-frame" {
            "root_ordinal" => Unsigned(*root_ordinal as u128),
            "frame_ordinal" => Unsigned(*frame_ordinal as u128),
            "depth" => Unsigned(*depth as u128),
            "parent_group" => Record(parent_group),
        },
        Permutation { root_ordinal, frame_ordinal, depth, group } => "rdfc-permutation" {
            "root_ordinal" => Unsigned(*root_ordinal as u128),
            "frame_ordinal" => Unsigned(*frame_ordinal as u128),
            "depth" => Unsigned(*depth as u128),
            "group" => Record(group),
        },
    }
}

impl std::fmt::Display for RdfcSearchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InitialFrame { root_ordinal } => write!(
                f,
                "initial frame: root ordinal={root_ordinal}, frame ordinal={root_ordinal}, depth=0, related group unavailable"
            ),
            Self::ChildFrame {
                root_ordinal,
                frame_ordinal,
                depth,
                parent_group,
            } => write!(
                f,
                "child frame: root ordinal={root_ordinal}, frame ordinal={frame_ordinal}, depth={depth}, parent group occurrences={}, distinct={}",
                parent_group.occurrences, parent_group.distinct
            ),
            Self::Permutation {
                root_ordinal,
                frame_ordinal,
                depth,
                group,
            } => write!(
                f,
                "permutation: root ordinal={root_ordinal}, frame ordinal={frame_ordinal}, depth={depth}, current group occurrences={}, distinct={}",
                group.occurrences, group.distinct
            ),
        }
    }
}

/// One already-built related group on the active n-degree path at refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcActiveGroup {
    /// Run-local ordinal of the frame owning this group.
    pub frame_ordinal: usize,
    /// Zero-based depth of that built frame.
    pub depth: usize,
    /// Multiplicity of the group's original related IDs.
    pub group: RdfcGroupStats,
}

/// A bounded summary of the built frames still active at finite refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdfcActivePath {
    /// Initial frame entry was refused before any related group was built.
    UnbuiltRoot,
    /// At least the root's active related group was already built.
    Active {
        /// The root frame's active related-hash group, not its first-degree group.
        root_group: RdfcGroupStats,
        /// Largest active group by occurrences; equal sizes select shallower depth.
        /// This is structural evidence, not a claim that this group consumed most work.
        largest_group: RdfcActiveGroup,
    },
}

/// Progress through the failing root's original first-degree hash group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcRootProgress {
    /// Full original first-degree group size, including any already-canonical IDs.
    pub first_degree_group_size: usize,
    /// Completed n-degree root searches within this first-degree group.
    pub completed_root_searches: usize,
}

/// Group-opening label availability, with canonical labels taking precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcGroupLabels {
    /// IDs already carrying canonical labels.
    pub canonical: RdfcGroupStats,
    /// Noncanonical IDs already labeled by the frame issuer when this group opened.
    pub temporary: RdfcGroupStats,
    /// IDs absent from both issuers when this group opened.
    pub unissued: RdfcGroupStats,
}

/// Recursion state of the current candidate at terminal refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcCandidateProgress {
    /// A child was selected and is awaiting entry or completion.
    pub pending_child: bool,
    /// Children still in the recursion iterator, excluding the pending child.
    pub remaining_children: usize,
}

/// One built group's terminal state, without retaining IDs or candidate paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcGroupObservation {
    /// Coordinates and complete original related-ID inventory.
    pub active: RdfcActiveGroup,
    /// Availability against the canonical and frame issuers, never candidate issuer.
    pub labels: RdfcGroupLabels,
    /// Absent when no candidate is active at the refused boundary.
    pub candidate: Option<RdfcCandidateProgress>,
    /// A completed candidate has already supplied a chosen path for this group.
    pub has_chosen_path: bool,
}

/// Fixed-size snapshots of built groups on the terminal active path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcGroupObservations {
    /// Current built group; the parent when child entry itself was refused.
    pub at_refusal: RdfcGroupObservation,
    /// Active group belonging to the root frame.
    pub root: RdfcGroupObservation,
    /// Largest active group, with the same shallower-depth tie rule as the path.
    pub largest: RdfcGroupObservation,
}

/// Finalized finite-refusal evidence owned by one control's last actual run.
///
/// This lives outside the native error and receipt payloads. It adds no heap
/// allocation, source read, event charge or stop poll. Initializing fixed metadata
/// and copying it at finalization are the only changes on successful runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdfcRefusalObservation {
    /// Present for full canonicalization; isolated internal n-degree calls do not
    /// have the surrounding first-degree group's progress.
    pub first_degree_group: Option<RdfcRootProgress>,
    /// Root and largest active group at the refused step.
    pub path: RdfcActivePath,
    /// Built-group evidence; absent only when `path` is `UnbuiltRoot`.
    pub groups: Option<RdfcGroupObservations>,
}

impl std::fmt::Display for RdfcRefusalObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(progress) = self.first_degree_group {
            write!(
                f,
                "first-degree group size={}, completed root searches in group={}; ",
                progress.first_degree_group_size, progress.completed_root_searches
            )?;
        } else {
            f.write_str("first-degree group progress unavailable; ")?;
        }
        match self.path {
            RdfcActivePath::UnbuiltRoot => {
                f.write_str("active root group unavailable (initial frame)")
            }
            RdfcActivePath::Active {
                root_group,
                largest_group,
            } => write!(
                f,
                "active root group occurrences={}, distinct={}; largest active group frame ordinal={}, depth={}, occurrences={}, distinct={}",
                root_group.occurrences,
                root_group.distinct,
                largest_group.frame_ordinal,
                largest_group.depth,
                largest_group.group.occurrences,
                largest_group.group.distinct
            ),
        }?;
        if let Some(groups) = self.groups {
            for (name, observation) in [
                ("at refusal", groups.at_refusal),
                ("root", groups.root),
                ("largest", groups.largest),
            ] {
                let labels = observation.labels;
                write!(
                    f,
                    "; {name} group frame ordinal={}, depth={}, canonical occurrences={}, distinct={}, temporary occurrences={}, distinct={}, unissued occurrences={}, distinct={}, chosen path={}",
                    observation.active.frame_ordinal,
                    observation.active.depth,
                    labels.canonical.occurrences,
                    labels.canonical.distinct,
                    labels.temporary.occurrences,
                    labels.temporary.distinct,
                    labels.unissued.occurrences,
                    labels.unissued.distinct,
                    observation.has_chosen_path
                )?;
                if let Some(candidate) = observation.candidate {
                    write!(
                        f,
                        ", pending child={}, remaining children excluding pending={}",
                        candidate.pending_child, candidate.remaining_children
                    )?;
                } else {
                    f.write_str(", candidate absent")?;
                }
            }
        }
        Ok(())
    }
}

/// A caller-selected finite search ceiling was reached before canonicalization
/// completed. The rejected event is excluded from the actual charged work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetExceeded {
    /// The caller-selected finite ceiling for this run.
    pub limit: u64,
    /// Actual charged work before refusal; the rejected event is excluded.
    pub work: SearchWork,
    /// The number of distinct blank nodes in the input that triggered
    /// exhaustion (diagnostic only).
    pub blank_count: usize,
    /// The refused step and the group available at that boundary.
    pub context: RdfcSearchContext,
}

impl purrdf_hash::error::StructuredError for BudgetExceeded {
    purrdf_hash::error_visit! {
        @record self { blank_count, limit, work, context } => "canonical-budget-exceeded" {
            "blank_count" => Unsigned(self.blank_count as u128),
            "limit" => Unsigned(u128::from(self.limit)),
            "charged_work" => Unsigned(u128::from(self.work.total())),
            "context" => Record(&self.context),
        }
    }
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "canonicalization reached the caller's finite search limit {} after {} charged events ({} blanks); {}",
            self.limit,
            self.work.total(),
            self.blank_count,
            self.context
        )
    }
}

impl std::error::Error for BudgetExceeded {}

/// The quad position a refused reserved IRI was found in.
///
/// A reserved IRI nested inside a triple term reports the position that triple term
/// itself occupies — the refusal is about the statement, and naming the outer slot
/// is what lets a caller find the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum TermPosition {
    /// The subject slot.
    Subject,
    /// The predicate slot.
    Predicate,
    /// The object slot.
    Object,
    /// The graph slot.
    Graph,
}

impl purrdf_hash::error::StructuredError for TermPosition {
    purrdf_hash::error_visit! {
        Subject => "canonical-position-subject" {},
        Predicate => "canonical-position-predicate" {},
        Object => "canonical-position-object" {},
        Graph => "canonical-position-graph" {},
    }
}

impl std::fmt::Display for TermPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Subject => "subject",
            Self::Predicate => "predicate",
            Self::Object => "object",
            Self::Graph => "graph",
        })
    }
}

/// Why canonicalization refused.
///
/// Search-budget exhaustion and reserved-vocabulary conflicts are separate
/// variants because they oblige a caller differently: a
/// [`BudgetExceeded`] dataset is well-formed and merely uncanonicalizable within
/// bounds, while a [`ReservedVocabulary`] dataset is one whose acceptance would have
/// been an identity collision. A consumer auditing a rejection needs to tell those
/// apart without parsing a message.
///
/// View entry points retain their backing reader's error type in `E`. Resident
/// entry points use [`Infallible`], so their read-failure variant is uninhabited.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CanonError<E = Infallible> {
    /// The rewritten dataset could not be frozen with its original diagnostic.
    Invalid(crate::RdfDiagnostic),
    /// Logical capacity or physical storage refusal during the rewrite.
    Storage(purrdf_lex::allocation::StorageError),
    /// The n-degree search's call/permutation budget was exhausted.
    BudgetExceeded(Box<BudgetExceeded>),
    /// The input carries an IRI in the profile's reserved namespace.
    ReservedVocabulary(ReservedVocabulary),
    /// The backing dataset refused a read or scoped scratch admission.
    /// No canonical result is returned.
    Read(E),
    /// Original refusal from the source's owned payload admission capability.
    OwnedAdmission(E),
    /// The caller stopped canonicalization. No canonical identity was published.
    Stopped,
    /// Exact charged-work counters cannot represent another event.
    CounterCapacity,
    /// The source cannot retain an owned canonical result or refusal.
    OwnedWorkspaceUnavailable,
    /// The nested-refinement labelling refused the input: the typed refusal of
    /// its definition (`input`, `graph`, `width` or `limit`). Only the default
    /// canonicalization family returns it.
    Refused(Box<crate::canonical_labelling::Refusal>),
    /// The lowering of the dataset for the labelling refused it: two different
    /// nested triple terms have one term-node digest, a collision of BLAKE3.
    /// Only the default canonicalization family returns it.
    Lowering(crate::canonical_labelling::LoweringRefusal),
    /// The source spelled one term with a different length when it was read
    /// again during the same run. A source must present the same dataset for the
    /// whole of a run; this refusal detects only a change of length, not a
    /// change of bytes that keeps it. No canonical result is returned.
    SourceInconsistent,
}

impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError for CanonError<E> {
    purrdf_hash::error_visit! {
        Invalid(cause) => "canonical-invalid" { "cause" => Cause(cause) },
        Storage(cause) => "canonical-storage" { "cause" => Cause(cause) },
        BudgetExceeded(cause) => "canonical-budget" { "cause" => Cause(cause.as_ref()) },
        ReservedVocabulary(cause) => "canonical-reserved" { "cause" => Cause(cause) },
        Read(cause) => "canonical-read" { "cause" => Cause(cause) },
        OwnedAdmission(cause) => "canonical-owned-admission" { "cause" => Cause(cause) },
        Stopped => "canonical-stopped" {},
        CounterCapacity => "canonical-counter-capacity" {},
        OwnedWorkspaceUnavailable => "canonical-owned-workspace-unavailable" {},
        Refused(refusal) => "canonical-refused" { "code" => Unsigned(u128::from(refusal.code())) },
        Lowering(cause) => "canonical-lowering" { "cause" => Cause(cause) },
        SourceInconsistent => "canonical-source-inconsistent" {},
    }
}

impl<E: std::fmt::Display> std::fmt::Display for CanonError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::BudgetExceeded(err) => err.fmt(f),
            Self::ReservedVocabulary(err) => err.fmt(f),
            Self::Read(error) => write!(f, "dataset read failed: {error}"),
            Self::OwnedAdmission(error) => {
                write!(f, "canonical payload admission failed: {error}")
            }
            Self::Stopped => f.write_str("canonicalization was stopped by the caller"),
            Self::CounterCapacity => {
                f.write_str("canonicalization charged-work counter cannot represent another event")
            }
            Self::OwnedWorkspaceUnavailable => {
                f.write_str("canonical payload requires source-owned workspace admission")
            }
            Self::Refused(refusal) => {
                write!(
                    f,
                    "the canonical labelling refused the input: {}",
                    labelled::refusal_name(refusal.as_ref())
                )
            }
            Self::Lowering(refusal) => {
                write!(
                    f,
                    "the lowering for the canonical labelling refused the input: {refusal}"
                )
            }
            Self::SourceInconsistent => f.write_str(
                "the source spelled a term with a different length when it was read again",
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for CanonError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::BudgetExceeded(err) => Some(err.as_ref()),
            Self::ReservedVocabulary(err) => Some(err),
            Self::Read(error) | Self::OwnedAdmission(error) => Some(error),
            Self::Lowering(refusal) => Some(refusal),
            Self::Stopped
            | Self::CounterCapacity
            | Self::OwnedWorkspaceUnavailable
            | Self::Refused(_)
            | Self::SourceInconsistent => None,
        }
    }
}

purrdf_lex::variant_from!(impl<E> CanonError<E> {
    Storage(purrdf_lex::allocation::StorageError),
    Invalid(crate::RdfDiagnostic),
    BudgetExceeded(Box<BudgetExceeded>),
    ReservedVocabulary(ReservedVocabulary)
});

impl CanonError {
    /// Preserve an algorithm refusal while selecting the backing reader's type.
    /// The algorithm itself has no read fault to convert or format.
    #[must_use]
    pub fn with_read_error<E>(self) -> CanonError<E> {
        match self {
            Self::Invalid(error) => CanonError::Invalid(error),
            Self::Storage(error) => CanonError::Storage(error),
            Self::BudgetExceeded(error) => CanonError::BudgetExceeded(error),
            Self::ReservedVocabulary(error) => CanonError::ReservedVocabulary(error),
            Self::Read(error) | Self::OwnedAdmission(error) => match error {},
            Self::Stopped => CanonError::Stopped,
            Self::CounterCapacity => CanonError::CounterCapacity,
            Self::OwnedWorkspaceUnavailable => CanonError::OwnedWorkspaceUnavailable,
            Self::Refused(refusal) => CanonError::Refused(refusal),
            Self::Lowering(refusal) => CanonError::Lowering(refusal),
            Self::SourceInconsistent => CanonError::SourceInconsistent,
        }
    }
}

/// The refusal surfaced by a [`FallibleDatasetView`]-generic view-canon entry point:
/// [`try_canonicalize_flat_view`], [`try_canonicalize_flat_graph_view`],
/// [`check_admissible_flat_view`] and [`try_flat_digest_view`].
///
/// [`Refused`](Self::Refused) retains the original [`CanonError`] from a ready
/// operation: reserved vocabulary, search exhaustion, direct owned-admission or
/// storage failure, or missing retention capability. [`NotReady`](Self::NotReady)
/// reports a failed source checkpoint, before or after the operation. A failed
/// checkpoint takes precedence over an inner refusal, so no result over an
/// incomplete read is published. These categories remain typed independently of
/// how their native causes are rendered.
///
/// [`NotReady`](Self::NotReady) carries the fault TYPED, not erased to a `String`:
/// `error`/`evidence` are exactly [`FallibleDatasetView::Error`] /
/// [`FallibleDatasetView::Evidence`], the same typed pair
/// [`FallibleDatasetView::operation_status`] itself reports. A caller that already
/// handles the view's own typed error elsewhere can match on that SAME type here
/// instead of re-deriving it from rendered text, so the audit record stays
/// machine-readable end to end.
///
/// The outer checkpoint distinction is exhaustive. Inner operation refusals
/// retain the native, non-exhaustive [`CanonError`] family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewCanonError<E, Ev> {
    /// [`checkpointed_drain`] observed the view's backing data at fault — see
    /// [`DrainCheckpoint`] for which of its two checkpoints reports `checkpoint`.
    NotReady {
        /// Which checkpoint observed the fault.
        checkpoint: DrainCheckpoint,
        /// The view's own typed operational root cause.
        error: E,
        /// The view's own deterministic evidence at the failure boundary.
        evidence: Ev,
    },
    /// A ready operation returned its original algorithm, admission, storage or
    /// capability refusal. Exactly [`try_canonicalize_view`]'s native error family.
    Refused(CanonError<E>),
}

impl<E: std::fmt::Display, Ev: std::fmt::Debug> std::fmt::Display for ViewCanonError<E, Ev> {
    /// Name which of the two refusal kinds fired: `NotReady` reports the
    /// checkpoint and the view's own error/evidence verbatim, `Refused`
    /// defers to [`CanonError`]'s own rendering — the two are never
    /// conflated into one generic message.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotReady {
                checkpoint,
                error,
                evidence,
            } => write!(
                f,
                "the view was not ready at the {checkpoint:?} checkpoint: {error} \
                 (evidence: {evidence:?})"
            ),
            Self::Refused(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static, Ev: std::fmt::Debug> std::error::Error
    for ViewCanonError<E, Ev>
{
    /// Both variants chain to a real underlying error — `NotReady` to the
    /// view's own typed fault, `Refused` to the wrapped [`CanonError`] — so a
    /// caller walking the standard `source()` chain never bottoms out early
    /// on this wrapper.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotReady { error, .. } => Some(error),
            Self::Refused(err) => Some(err),
        }
    }
}

impl<E, Ev> From<DrainFailure<E, Ev>> for ViewCanonError<E, Ev> {
    /// A [`DrainFailure`] is always a not-ready-view refusal, never an
    /// input refusal — the conversion is total and loses nothing: the
    /// checkpoint, error, and evidence all carry straight through into
    /// [`ViewCanonError::NotReady`].
    fn from(failure: DrainFailure<E, Ev>) -> Self {
        Self::NotReady {
            checkpoint: failure.checkpoint,
            error: failure.error,
            evidence: failure.evidence,
        }
    }
}

/// The first reserved IRI reachable at `id` — through triple terms and literal
/// datatypes — or `None`.
///
/// The datatype slot is swept even though the overlay never lowers a sentinel into
/// one: the rule a consumer audits is "no reserved IRI anywhere", and a rule with a
/// carve-out for the one position that happens to be safe today is a rule nobody can
/// check. Sweeping it costs a comparison on a term already resolved.
///
/// The walk runs over a work list in depth-first order: a literal's datatype is
/// visited next, and a triple term's subject is visited next with its predicate and
/// object held back until the subject's whole nesting is done. The first reserved
/// IRI met ends the walk. A term that is not a triple term pushes nothing, so the
/// common case allocates nothing.
fn reserved_in_term<D: DatasetView, R: crate::WorkspaceReservation<Error = D::ReadError>>(
    ds: &D,
    id: D::Id,
    stop: Option<&dyn crate::StopSignal>,
    memory: &mut Memory<'_, rendering::ScratchGrant<R>>,
    found: &mut impl FnMut(&str) -> Result<(), CanonError<D::ReadError>>,
) -> Result<(), CanonError<D::ReadError>> {
    let mut held: WorkList<D::Id, 8> = WorkList::new();
    let result = (|| {
        let mut next = Some(id);
        while let Some(id) = next.take().or_else(|| held.pop()) {
            check_stop(stop).map_err(CanonError::with_read_error)?;
            let Some(guard) = ds.resolve_if_ready(id) else {
                return Ok(());
            };
            match guard.term() {
                TermRef::Iri(iri) => {
                    if let Some(iri) = refusal::candidate_iri(iri) {
                        return found(iri);
                    }
                }
                TermRef::Literal { datatype, .. } => next = Some(datatype),
                TermRef::Triple { s, p, o } => {
                    held.try_push_admitted(o, memory)?;
                    held.try_push_admitted(p, memory)?;
                    next = Some(s);
                }
                TermRef::Blank { .. } => {}
            }
        }
        Ok(())
    })();
    let result = result.map_err(|error| memory.admission_mut().restore(error));
    let released = held
        .release_admitted(memory)
        .map_err(|cause| memory.admission_mut().restore(CanonError::Storage(cause)));
    result.and(released)
}

/// The view's reserved-namespace violation within `scope`, or `None` if it is
/// admissible.
///
/// Returns the LEAST `(position, iri)` rather than the first one encountered. The
/// difference only shows on a dataset carrying several violations — which is already
/// refused either way — but "first encountered" would mean statement order, and
/// statement order is interning order, which differs between backends holding the
/// same dataset. The refusal was always total; this makes the DIAGNOSTIC total too,
/// so a corpus can pin the reported position and a consumer comparing two
/// implementations' rejections is comparing something well defined.
fn reserved_vocabulary<D: DatasetView>(
    ds: &D,
    scope: CanonScope<D::Id>,
    presentation: CanonPresentation,
) -> Result<Option<ReservedVocabulary>, CanonError<D::ReadError>> {
    reserved_vocabulary_with_stop(ds, scope, presentation, None)
}

fn reserved_vocabulary_with_stop<D: DatasetView>(
    ds: &D,
    scope: CanonScope<D::Id>,
    presentation: CanonPresentation,
    stop: Option<&dyn crate::StopSignal>,
) -> Result<Option<ReservedVocabulary>, CanonError<D::ReadError>> {
    // Preserve the scan's initial stop checkpoint before source reservation.
    check_stop(stop).map_err(CanonError::with_read_error)?;
    let reservation = ds.reserve_workspace(0).map_err(CanonError::Read)?;
    rendering::ScratchGrant::new(reservation).run(|memory| {
        let mut worst: Option<refusal::RefusalBuilder<D::ReadError>> = None;
        collect_components_after_stop::<_, D::ReadError>(
            ds,
            scope,
            presentation,
            stop,
            &mut |comp| {
                let (s, p, o, g) = comp.slots();
                for (slot, position) in [
                    (Some(s), TermPosition::Subject),
                    (Some(p), TermPosition::Predicate),
                    (Some(o), TermPosition::Object),
                    (g, TermPosition::Graph),
                ] {
                    // `Slot::Sentinel` is the overlay's OWN lowering — of a row this view
                    // holds natively, or of one a base quad spelled and `collect_components`
                    // folded back — and `AnnotationGraph(None)` carries no term at all;
                    // neither is a violation. Every OTHER slot of a folded row still arrives
                    // here as `Slot::Term`, so the fold cannot smuggle a reserved IRI past
                    // this sweep by hiding it in a triple term or an annotation predicate.
                    let Some(Slot::Term(id) | Slot::AnnotationGraph(Some(id))) = slot else {
                        continue;
                    };
                    reserved_in_term(ds, id, stop, memory, &mut |iri| match &mut worst {
                        Some(builder) => builder.consider(iri, position),
                        None => {
                            worst = Some(refusal::RefusalBuilder::new(ds, iri, position)?);
                            Ok(())
                        }
                    })?;
                }
                Ok(())
            },
        )?;
        worst.map(refusal::RefusalBuilder::finish).transpose()
    })
}

impl<'a, D: DatasetView> CanonState<'a, D> {
    /// Seed the operation without reading its source. Admission and incidence
    /// collection run only after a selected stop signal has been attached.
    fn new(
        ds: &'a D,
        scope: CanonScope<D::Id>,
        presentation: CanonPresentation,
        hash: CanonHash,
        run: &'a SearchRun<'a>,
    ) -> Self {
        Self {
            ds,
            scope,
            presentation,
            blanks: Vec::new(),
            first_degree: Vec::new(),
            canonical: IdIssuer::new(CANON_PREFIX, run.admit.issuers()),
            hash,
            run,
            stop: run.stop(),
        }
    }

    fn collect_incidence<R, F>(
        &mut self,
        memory: &mut Memory<'_, rendering::ScratchGrant<R, F>>,
    ) -> Result<memo::Footprints<D::Id>, CanonError<D::ReadError>>
    where
        R: crate::WorkspaceReservation<Error = D::ReadError>,
        F: FnOnce() -> Result<R, D::ReadError>,
    {
        let mut footprints = memo::Footprints::new();
        // One buffer for the distinct blanks of each component in turn.
        let mut mentioned: Vec<D::Id> = Vec::new();
        collect_components::<_, D::ReadError>(
            self.ds,
            self.scope,
            self.presentation,
            self.stop,
            &mut |comp| {
                mentioned.clear();
                comp.try_for_each_blank(self.ds, self.scope, self.stop, &mut |b| {
                    // Restore this account's cause before the nested term
                    // walk cleans up and interprets its own storage marker.
                    memory
                        .push(&mut mentioned, b)
                        .map_err(|cause| memory.admission_mut().restore(CanonError::Storage(cause)))
                })?;
                mentioned.sort_unstable();
                mentioned.dedup();
                footprints
                    .push(comp, &mentioned, memory)
                    .map_err(CanonError::Storage)
            },
        )?;
        memory.release_vec(mentioned).map_err(CanonError::Storage)?;
        footprints.finish();
        self.blanks = footprints.blanks(memory).map_err(CanonError::Storage)?;
        Ok(footprints)
    }

    fn release_incidence<S: Admission + ?Sized>(
        &mut self,
        footprints: memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        memory.release_vec(std::mem::take(&mut self.blanks))?;
        footprints.release(memory)
    }

    fn check_stop(&self) -> Result<(), CanonError> {
        self.run.check_stop().map_err(|_| CanonError::Stopped)
    }

    fn blank_ordinal(&self, identifier: D::Id) -> usize {
        // INVARIANT: a caller passes a root taken from `blanks`, a blank issued by an
        // issuer, or a related blank that `hash_related_blank_node` found issued or
        // looked up in `blanks`; it refuses any other, so no view can reach this
        // `expect` with an uncollected blank.
        self.blanks
            .binary_search(&identifier)
            .expect("a search frame identifies a collected blank")
    }

    fn charge_search(
        &self,
        event: SearchEvent,
        context: impl FnOnce() -> (
            RdfcSearchContext,
            RdfcActivePath,
            Option<RdfcGroupObservations>,
        ),
    ) -> Result<(), CanonError> {
        self.run.charge(event).map_err(|failure| match failure {
            SearchRefusal::Stopped => CanonError::Stopped,
            SearchRefusal::CounterCapacity => CanonError::CounterCapacity,
            SearchRefusal::Limit => {
                let SearchPolicy::Finite(limit) = self.run.policy() else {
                    // `SearchRun::charge` returns `Limit` only inside the arm that
                    // matched `SearchPolicy::Finite`, and the policy never changes.
                    unreachable!("only a finite policy can refuse its logical ceiling")
                };
                let (context, path, groups) = context();
                self.run.observe_rdfc_refusal(&RdfcRefusalObservation {
                    first_degree_group: None,
                    path,
                    groups,
                });
                CanonError::BudgetExceeded(Box::new(BudgetExceeded {
                    blank_count: self.blanks.len(),
                    limit,
                    work: self.run.work(),
                    context,
                }))
            }
        })
    }

    /// Run the full algorithm, returning the original [`CanonError`] on refusal.
    ///
    /// The reserved-vocabulary sweep runs FIRST, before any hashing. That ordering
    /// is deliberate: a dataset that is both inadmissible and pathologically
    /// symmetric must be refused for the reason that makes it dangerous, and it
    /// must be refused without spending the poison budget deciding so.
    fn run_fallible(self) -> Result<Canonicalized<D::Id>, CanonError<D::ReadError>> {
        self.with_issued_labels(|canonical, issuer_memory| {
            issuer_memory.release_vec(std::mem::take(&mut canonical.canonical.order))?;
            canonical.run.phase(CanonPhase::Output);
            let mut result = result::ResultBuilder::new(canonical.ds, canonical.presentation)?;
            let reservation = canonical
                .ds
                .reserve_workspace(0)
                .map_err(CanonError::Read)?;
            rendering::ScratchGrant::new(reservation).run(|memory| {
                canonical.emit_canonical_lines(memory, &mut result)?;
                result.reserve_labels(canonical.canonical.issued.len())?;
                let prefix = canonical.canonical.prefix;
                let text = std::mem::take(&mut canonical.canonical.text);
                for (id, start) in std::mem::take(&mut canonical.canonical.issued) {
                    canonical
                        .run
                        .check_stop()
                        .map_err(|_| CanonError::Stopped)?;
                    result
                        .issued_label(id, IdIssuer::<D::Id>::label_range(prefix, &text, start))?;
                }
                issuer_memory.release_bytes(std::mem::take(&mut canonical.canonical.map_bytes))?;
                result.sort_issued_labels();
                canonical
                    .run
                    .check_stop()
                    .map_err(|_| CanonError::Stopped)?;
                let capacity = text.capacity();
                // The arena moves to an owned result. Admit it on the new
                // grant before returning its charge on the original grant.
                result.adopt_label_text(text)?;
                issuer_memory.release_bytes(capacity)?;
                result.finish(canonical.stop)
            })
        })
    }

    /// The digest of the canonical document, computed as its lines are produced.
    ///
    /// The document is neither reserved nor built. The owned workspace is still
    /// required, and created at the point the document run creates it, so a view
    /// without one is refused as it is there; nothing is charged to it.
    fn digest_fallible<H: output::Absorb>(
        self,
        hasher: H,
    ) -> Result<[u8; 32], CanonError<D::ReadError>> {
        self.with_issued_labels(|canonical, issuer_memory| {
            issuer_memory.release_vec(std::mem::take(&mut canonical.canonical.order))?;
            canonical.run.phase(CanonPhase::Output);
            let _owned = ownership::SourceGrant::new(canonical.ds)?;
            let reservation = canonical
                .ds
                .reserve_workspace(0)
                .map_err(CanonError::Read)?;
            let mut sink = output::Streamed::new(hasher, canonical.run)?;
            let digest = rendering::ScratchGrant::new(reservation).run(|memory| {
                canonical.emit_canonical_lines(memory, &mut sink)?;
                // One poll per issued label, as the document run makes, over nothing.
                for _ in 0..canonical.canonical.issued.len() {
                    canonical
                        .run
                        .check_stop()
                        .map_err(|_| CanonError::Stopped)?;
                }
                sink.finish()
            })?;
            // No label leaves a digest run, so its issuer storage is returned whole.
            drop(std::mem::take(&mut canonical.canonical.issued));
            issuer_memory.release_bytes(std::mem::take(&mut canonical.canonical.map_bytes))?;
            issuer_memory.release_string(std::mem::take(&mut canonical.canonical.text))?;
            Ok(digest)
        })
    }

    /// Admit and issue labels once for both typed relabeling and canonical text.
    fn with_issued_labels<T>(
        mut self,
        consume: impl FnOnce(
            &mut Self,
            &mut Memory<'_, dyn Admission + '_>,
        ) -> Result<T, CanonError<D::ReadError>>,
    ) -> Result<T, CanonError<D::ReadError>> {
        self.check_stop().map_err(CanonError::with_read_error)?;
        if !matches!(self.scope, CanonScope::Rdf11)
            && let Some(violation) =
                reserved_vocabulary_with_stop(self.ds, self.scope, self.presentation, self.stop)?
        {
            return Err(CanonError::ReservedVocabulary(violation));
        }
        let source = self.ds;
        let scratch = rendering::ScratchGrant::deferred(|| source.reserve_workspace(0));
        if !self.run.admit.issuers() {
            // The default drops the source workspace before output as before.
            scratch.run(|memory| self.search(memory))?;
            let mut resident = purrdf_lex::allocation::Resident;
            let bytes = self.canonical.retained_bytes()?;
            let mut local = Memory::resume(&mut resident as &mut dyn Admission, bytes);
            return consume(&mut self, &mut local);
        }
        scratch.run(move |memory| {
            self.search(memory)?;
            // Only output needs an erased borrow. Search retains its native
            // concrete account, and issued labels cannot leave its scope.
            memory.with_account(|account, live| {
                let mut retained = Memory::resume(account as &mut dyn Admission, live);
                let value = consume(&mut self, &mut retained);
                (value, retained.admitted_bytes())
            })
        })
    }

    fn search<R, F>(
        &mut self,
        memory: &mut Memory<'_, rendering::ScratchGrant<R, F>>,
    ) -> Result<(), CanonError<D::ReadError>>
    where
        R: crate::WorkspaceReservation<Error = D::ReadError>,
        F: FnOnce() -> Result<R, D::ReadError>,
    {
        let footprints = self.collect_incidence(memory)?;
        self.run.phase(CanonPhase::Search);
        self.run_inner(&footprints, memory)?;
        self.release_incidence(footprints, memory)
            .map_err(CanonError::Storage)
    }

    fn run_inner<S: Admission + ?Sized>(
        &mut self,
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        // §4.4 step 3: first-degree hash of every blank, grouped by hash. One scratch
        // account and one line arena serve every blank in turn.
        let mut first_degree = Vec::new();
        memory
            .reserve(&mut first_degree, self.blanks.len())
            .map_err(CanonError::Storage)?;
        let source = self.ds;
        rendering::ScratchGrant::deferred(|| source.reserve_workspace(0)).run(|scratch| {
            let mut lines = rendering::LineArena::default();
            let mut record = |b, h| {
                // Both scalar and batch traversal emit one digest per blank, in order.
                debug_assert_eq!(self.blanks.get(first_degree.len()), Some(&b));
                first_degree.push(h);
            };
            if self.hash == CanonHash::Sha256
                && self.stop.is_none()
                && self.blanks.len() >= purrdf_hash::sha2::Sha256Batch::CAPACITY
                && purrdf_hash::sha2::Sha256Batch::is_parallel()
                // The batch caller and drain used under 12 KiB of stack in
                // the native release build. Leave room for build variation
                // without borrowing the renderer's normal stack margin.
                && purrdf_stack::remaining() >= purrdf_stack::MARGIN_BYTES + 32 * 1024
            {
                self.hash_first_degree_batch(footprints, &mut lines, scratch, &mut record)?;
            } else {
                for &b in &self.blanks {
                    self.check_stop().map_err(CanonError::with_read_error)?;
                    let h = self.hash_first_degree(b, footprints, &mut lines, scratch)?;
                    record(b, h);
                }
            }
            lines.release(scratch).map_err(CanonError::Storage)
        })?;

        // Sort ordinals, not the large digest values. The blank ordinal breaks
        // equal-hash ties in the same order as first-degree traversal.
        let mut by_hash = Vec::new();
        memory
            .reserve(&mut by_hash, first_degree.len())
            .map_err(CanonError::Storage)?;
        by_hash.extend(0..first_degree.len());
        by_hash.sort_unstable_by(|&a, &b| first_degree[a].cmp(&first_degree[b]).then(a.cmp(&b)));
        self.first_degree = first_degree;
        let result = self
            .canonical
            .reserve_complete(self.blanks.len(), memory)
            .map_err(CanonError::Storage)
            .and_then(|()| self.issue_degree_groups(&by_hash, footprints, memory));
        let groups_released = memory.release_vec(by_hash).map_err(CanonError::Storage);
        let digests_released = memory
            .release_vec(std::mem::take(&mut self.first_degree))
            .map_err(CanonError::Storage);
        result.and(groups_released).and(digests_released)
    }

    fn issue_degree_groups<S: Admission + ?Sized>(
        &mut self,
        by_hash: &[usize],
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let first_degree = &self.first_degree;
        let groups = by_hash.chunk_by(|&a, &b| first_degree[a] == first_degree[b]);
        // §4.4 step 4: issue canonical ids to uniquely-hashed blanks, ascending hash.
        // Defer hash-colliding groups to the n-degree pass.
        for group in groups {
            self.check_stop().map_err(CanonError::with_read_error)?;
            if let [blank] = group {
                self.canonical.issue(self.blanks[*blank], memory)?;
            }
        }

        // §4.4 step 5: resolve each ambiguous group via the n-degree search.
        let mut remaining = by_hash;
        while let Some(group) = remaining
            .chunk_by(|&a, &b| self.first_degree[a] == self.first_degree[b])
            .next()
        {
            if group.len() > 1 {
                self.check_stop().map_err(CanonError::with_read_error)?;
                // 5.2–5.3: search each not-yet-canonical blank with a fresh issuer.
                self.issue_ambiguous_group(group, footprints, memory)?;
            }
            remaining = &remaining[group.len()..];
        }
        self.check_stop().map_err(CanonError::with_read_error)
    }

    fn issue_ambiguous_group<S: Admission + ?Sized>(
        &mut self,
        group: &[usize],
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let mut paths = Vec::new();
        let mut issuers = Vec::new();
        let source_admitted = self.run.admit.issuers();
        let mut resident = purrdf_lex::allocation::Resident;
        let mut local = Memory::new(&mut resident);
        let result = (|| {
            for &blank in group {
                self.check_stop().map_err(CanonError::with_read_error)?;
                let b = self.blanks[blank];
                if self.canonical.has(b) {
                    continue;
                }
                memory
                    .reserve_for_push(&mut paths)
                    .map_err(CanonError::Storage)?;
                // Keep the source-admitted sort record independent of the
                // issuer's backing storage and in-memory representation.
                if source_admitted {
                    memory.reserve_for_push(&mut issuers)?;
                } else {
                    local.reserve_for_push(&mut issuers)?;
                }
                let mut temp = IdIssuer::new(TEMP_PREFIX, source_admitted);
                temp.issue(b, memory)?;
                let (hash, issuer) = self
                    .hash_n_degree(b, temp, footprints, memory)
                    .inspect_err(|error| {
                        if matches!(error, CanonError::BudgetExceeded(_)) {
                            self.run.observe_rdfc_root_progress(RdfcRootProgress {
                                first_degree_group_size: group.len(),
                                completed_root_searches: paths.len(),
                            });
                        }
                    })?;
                paths.push((hash, issuers.len()));
                issuers.push(Some(issuer));
            }
            // Each issuer slot also records its original search order.
            paths.sort_unstable();
            for &(_, slot) in &paths {
                // INVARIANT: each `(hash, slot)` was pushed with a distinct `issuers.len()`
                // and sorting only permutes the pairs, so every slot is taken once.
                let issuer = issuers[slot]
                    .take()
                    .expect("each path owns one issuer slot");
                for &b in issuer.order() {
                    self.check_stop().map_err(CanonError::with_read_error)?;
                    self.canonical.issue(b, memory)?;
                }
                issuer.release(memory)?;
            }
            Ok(())
        })();
        let released = memory.release_vec(paths).map_err(CanonError::Storage);
        let slots_released = if source_admitted {
            memory.release_vec(issuers)
        } else {
            local.release_vec(issuers)
        }
        .map_err(CanonError::Storage);
        result.and(released).and(slots_released)
    }

    /// Hash First Degree Quads (RDFC-1.0 §4.6) for blank `b`. The lines of one
    /// blank node share `lines`, one text buffer with an offset pair per line,
    /// which is cleared here and reused by the next blank node.
    fn hash_first_degree<S: Admission + ?Sized>(
        &self,
        b: D::Id,
        footprints: &memo::Footprints<D::Id>,
        lines: &mut rendering::LineArena,
        memory: &mut Memory<'_, S>,
    ) -> Result<HashHex, CanonError<D::ReadError>> {
        self.render_first_degree(b, footprints, lines, memory)?;
        hash_lines(self.hash, lines.iter(), self.stop).map_err(CanonError::with_read_error)
    }

    fn render_first_degree<S: Admission + ?Sized>(
        &self,
        b: D::Id,
        footprints: &memo::Footprints<D::Id>,
        lines: &mut rendering::LineArena,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let render = BlankRender::FirstDegree { focus: b };
        lines.clear();
        for &(_, index) in footprints.incident(b) {
            let comp = footprints.component(index);
            self.check_stop().map_err(CanonError::with_read_error)?;
            let start = lines.text.len();
            self.write_component(comp, render, &mut lines.text, memory)?;
            memory.push(&mut lines.spans, (start, lines.text.len()))?;
        }
        lines.sort();
        Ok(())
    }

    /// Keep the source read and map insertion order. Only the digest work
    /// for already rendered messages moves together. A caller with an
    /// installed stop signal retains the original polling checkpoints.
    #[inline(never)]
    fn hash_first_degree_batch<S: Admission + ?Sized>(
        &self,
        footprints: &memo::Footprints<D::Id>,
        lines: &mut rendering::LineArena,
        memory: &mut Memory<'_, S>,
        record: &mut impl FnMut(D::Id, HashHex),
    ) -> Result<(), CanonError<D::ReadError>> {
        use purrdf_hash::sha2::Sha256Batch;

        let mut batch = Sha256Batch::new();
        let mut ids = [None; Sha256Batch::CAPACITY];
        let mut pending = 0;
        for &b in &self.blanks {
            self.check_stop().map_err(CanonError::with_read_error)?;
            self.render_first_degree(b, footprints, lines, memory)?;
            if batch.push(lines.iter().map(str::as_bytes)) {
                ids[pending] = Some(b);
                pending += 1;
                if pending == Sha256Batch::CAPACITY {
                    record_first_degree_batch(&mut batch, &ids, record);
                    pending = 0;
                }
            } else {
                record_first_degree_batch(&mut batch, &ids, record);
                pending = 0;
                let digest = hash_lines(self.hash, lines.iter(), None)
                    .map_err(CanonError::with_read_error)?;
                record(b, digest);
            }
        }
        record_first_degree_batch(&mut batch, &ids, record);
        Ok(())
    }

    /// Hash N-Degree Quads (RDFC-1.0 §4.8): the gossip-path permutation search.
    fn hash_n_degree<S: Admission + ?Sized>(
        &self,
        identifier: D::Id,
        mut issuer: IdIssuer<D::Id>,
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<IssuedHash<D::Id>, CanonError<D::ReadError>> {
        // The active path owns one issuer. A group tries permutations from
        // its entry prefix and saves only its winning extension. A child
        // continues the same live path without copying the parent's prefix.
        let mut frame = self.n_degree_frame(identifier, &issuer, footprints, memory, || {
            (
                RdfcSearchContext::InitialFrame {
                    root_ordinal: self.blank_ordinal(identifier),
                },
                RdfcActivePath::UnbuiltRoot,
                None,
            )
        })?;
        let mut memo = memo::Memo::new(footprints).map_err(CanonError::Storage)?;
        let mut reused = None;
        let mut parents: WorkList<NDegreeFrame<D::Id>, 8> = WorkList::default();
        let charge = Charge::new(self.run.admit.search_state());
        loop {
            let frame_identifier = frame.identifier;
            if reused.is_none() {
                if let Some(group) = frame.group.as_mut() {
                    if let Some(mut candidate) = group.candidate.take() {
                        if let Some(related) = candidate.start_next() {
                            // §4.8 step 5.4.5: suspend this path while its child runs.
                            self.check_stop().map_err(CanonError::with_read_error)?;
                            candidate.dependency_prefix = candidate
                                .dependency_prefix
                                .max(group.permutations.items.len() - candidate.remaining());
                            candidate.pending = Some(related);
                            group.candidate = Some(candidate);
                            let child =
                                self.n_degree_frame(related, &issuer, footprints, memory, || {
                                    let depth = parents.len();
                                    let observation = self.refusal_group(
                                        self.blank_ordinal(frame_identifier),
                                        depth,
                                        &issuer,
                                        group,
                                    );
                                    let parent_group = observation.active.group;
                                    let context = RdfcSearchContext::ChildFrame {
                                        root_ordinal: self.blank_ordinal(identifier),
                                        frame_ordinal: self.blank_ordinal(related),
                                        depth: depth + 1,
                                        parent_group,
                                    };
                                    let (path, groups) =
                                        self.refusal_path(observation, &issuer, &mut parents);
                                    (context, path, Some(groups))
                                })?;
                            let permutations = &group.permutations;
                            // INVARIANT: the parent stored its candidate a few lines above.
                            let candidate = group
                                .candidate
                                .as_mut()
                                .expect("the parent retained its suspended candidate");
                            reused = memo.lookup(self, related, &mut issuer, memory, |id| {
                                if candidate.dependency_prefix < permutations.items.len() {
                                    candidate.dependency_prefix = candidate
                                        .dependency_prefix
                                        .max(permutations.required_prefix(id));
                                }
                            })?;
                            if charge.admit() {
                                parents.try_push_admitted(frame, memory)?;
                            } else {
                                parents.try_push(frame).map_err(|_| {
                                    purrdf_lex::allocation::StorageError::AllocationFailed
                                })?;
                            }
                            #[cfg(test)]
                            self.run
                                .deepest
                                .set(self.run.deepest.get().max(parents.len()));
                            frame = child;
                            continue;
                        }
                        // 5.4.6: first path wins ties, exactly as in permutation order.
                        if group
                            .chosen_path
                            .as_ref()
                            .is_none_or(|best| candidate.path.as_str() < best.as_str())
                        {
                            if !group.permutations.done {
                                let suffix = &issuer.order()[group.prefix.count..];
                                group.chosen_suffix.clear();
                                charge.reserve(memory, &mut group.chosen_suffix, suffix.len())?;
                                group.chosen_suffix.extend_from_slice(suffix);
                            }
                            // The loser's buffers, or the first winner's empty
                            // ones, serve the next permutation.
                            let mut candidate = candidate;
                            match group.chosen_path.as_mut() {
                                Some(best) => std::mem::swap(best, &mut candidate.path),
                                None => {
                                    group.chosen_path = Some(std::mem::take(&mut candidate.path));
                                }
                            }
                            group.recycle(candidate);
                        } else {
                            group.recycle(candidate);
                        }
                        // A sole candidate already owns the winning extension.
                        // Only reset the live state if another candidate can run.
                        if !group.permutations.done {
                            issuer.rewind(group.prefix);
                        }
                    }

                    if group.permutations.advance() {
                        // Charge every attempt, including pruned ones. A refusal
                        // can reorder the group inventory, so borrow only on success.
                        self.charge_search(SearchEvent::RdfcPermutation, || {
                            let frame_ordinal = self.blank_ordinal(frame_identifier);
                            let depth = parents.len();
                            let observation =
                                self.refusal_group(frame_ordinal, depth, &issuer, group);
                            let group = observation.active.group;
                            let context = RdfcSearchContext::Permutation {
                                root_ordinal: self.blank_ordinal(identifier),
                                frame_ordinal,
                                depth,
                                group,
                            };
                            let (path, groups) =
                                self.refusal_path(observation, &issuer, &mut parents);
                            (context, path, Some(groups))
                        })
                        .map_err(CanonError::with_read_error)?;
                        let (mut path, mut recursion) = group.spare.take();
                        let mut pruned = false;
                        for related in group.permutations.current() {
                            self.check_stop().map_err(CanonError::with_read_error)?;
                            if let Some(id) = self.canonical.issued_for(related) {
                                charge.push_str(memory, &mut path, "_:")?;
                                charge.push_str(memory, &mut path, id)?;
                            } else {
                                if !issuer.has(related) {
                                    charge.push(memory, &mut recursion, related)?;
                                }
                                charge.push_str(memory, &mut path, "_:")?;
                                let id = issuer.issue(related, memory)?;
                                charge.push_str(memory, &mut path, id)?;
                            }
                            // 5.4.4.3: appending cannot repair a strictly greater
                            // lexicographic prefix, even when it is shorter than best.
                            if group
                                .chosen_path
                                .as_ref()
                                .is_some_and(|best| path.as_str() > best.as_str())
                            {
                                pruned = true;
                                break;
                            }
                        }
                        if !pruned {
                            group.candidate = Some(NDegreeCandidate {
                                path,
                                recursion,
                                started: 0,
                                pending: None,
                                dependency_prefix: if group.fresh_distinct {
                                    0
                                } else {
                                    group.permutations.items.len()
                                },
                            });
                        } else {
                            group.spare.recycle(path, recursion);
                            issuer.rewind(group.prefix);
                        }
                        continue;
                    }

                    // 5.5–5.6: finish this related-hash group and adopt its winner.
                    // INVARIANT: this arm is inside `if let Some(group) = frame.group.as_mut()`.
                    let group = frame.group.take().expect("the active group is present");
                    charge.push_str(
                        memory,
                        &mut frame.data,
                        group.chosen_path.as_deref().unwrap_or(""),
                    )?;
                    if self.run.admit.related_inventory() {
                        // The bucket stayed charged while this group suspended for its children.
                        memory.release_vec(group.permutations.items)?;
                    }
                    charge.release_vec(memory, group.permutations.idx)?;
                    if let Some(path) = group.chosen_path {
                        charge.release_string(memory, path)?;
                    }
                    charge.release_string(memory, group.spare.path)?;
                    charge.release_vec(memory, group.spare.recursion)?;
                    for &id in &group.chosen_suffix {
                        issuer.issue(id, memory)?;
                    }
                    charge.release_vec(memory, group.chosen_suffix)?;
                    continue;
                }

                if let Some((hash, mut related)) = frame.related.next() {
                    self.check_stop().map_err(CanonError::with_read_error)?;
                    charge.push_str(memory, &mut frame.data, hash.as_str())?;
                    // INVARIANT (the two `fixed_label` expects below): `single` holds only
                    // when every `related` id returned `Some` from this closure, and
                    // neither issuer changes while the sort runs.
                    let fixed_label = |id| {
                        self.canonical
                            .issued_for(id)
                            .or_else(|| issuer.issued_for(id))
                    };
                    // Distinct fresh IDs always emit the same complete initial label path
                    // and leave the same next ordinal, regardless of their identities.
                    let mut fresh_distinct = true;
                    for (position, &id) in related.iter().enumerate() {
                        self.check_stop().map_err(CanonError::with_read_error)?;
                        if fixed_label(id).is_some() || related[..position].contains(&id) {
                            fresh_distinct = false;
                            break;
                        }
                    }
                    let single = related.iter().all(|&id| fixed_label(id).is_some());
                    if single {
                        // Every candidate has no recursion and the same final issuer.
                        // Choose its minimum fixed-label concatenation once, retaining
                        // the complete group inventory for refusal observations.
                        related.sort_unstable_by(|&left, &right| {
                            fixed_label_order(
                                fixed_label(left).expect("the group has only fixed labels"),
                                fixed_label(right).expect("the group has only fixed labels"),
                            )
                        });
                    }
                    frame.group = Some(NDegreeGroup {
                        permutations: Permutations::new(related, single, charge, memory)?,
                        fresh_distinct,
                        prefix: issuer.prefix(),
                        chosen_path: None,
                        chosen_suffix: Vec::new(),
                        candidate: None,
                        spare: Spare::new(),
                    });
                    continue;
                }
            }
            frame.related.release(memory)?;
            let cached = reused.take();
            let hash = cached.unwrap_or_else(|| digest_hex(self.hash, frame.data.as_bytes()));
            charge.release_string(memory, std::mem::take(&mut frame.data))?;
            let Some(mut parent) = parents.pop() else {
                memo.release(memory).map_err(CanonError::Storage)?;
                if charge.admit() {
                    parents.release_admitted(memory)?;
                }
                return Ok((hash, issuer));
            };
            // INVARIANT: a frame is pushed onto `parents` only while its `group` and
            // that group's `candidate` are set, and neither is cleared while a child runs.
            let group = parent.group.as_mut().expect("a child has a parent group");
            let candidate = group
                .candidate
                .as_mut()
                .expect("a child has a suspended candidate");
            if cached.is_none() {
                let permutations = &group.permutations;
                let dependency_prefix = &mut candidate.dependency_prefix;
                memo.completed(
                    self,
                    (frame_identifier, hash),
                    &issuer,
                    frame.entry_count,
                    memory,
                    |id| {
                        if *dependency_prefix < permutations.items.len() {
                            *dependency_prefix =
                                (*dependency_prefix).max(permutations.required_prefix(id));
                        }
                    },
                )?;
            }
            // INVARIANT: the loop above sets `pending = Some(related)` immediately before
            // it suspends this candidate and pushes the child frame; only that child's
            // completion reaches this point, and nothing clears `pending` in between.
            let related = candidate
                .pending
                .take()
                .expect("a child has its related ID");
            // INVARIANT: `related` entered `recursion` only when `issuer` lacked it, and the
            // same step issued it; a child only appends to `issuer`, and a rewind goes no
            // further back than this group's entry prefix, which precedes that issuance.
            let label = issuer
                .issued_for(related)
                .expect("a child preserves the temporary label issued by its parent");
            charge.push_str(memory, &mut candidate.path, "_:")?;
            charge.push_str(memory, &mut candidate.path, label)?;
            charge.push_str(memory, &mut candidate.path, "<")?;
            charge.push_str(memory, &mut candidate.path, hash.as_str())?;
            charge.push_str(memory, &mut candidate.path, ">")?;
            // 5.4.5.5: after appending the complete child result, a strictly
            // greater prefix cannot win regardless of the remaining children.
            if group
                .chosen_path
                .as_ref()
                .is_some_and(|best| candidate.path.as_str() > best.as_str())
            {
                // Every completed child has the same focus, next ordinal and reached
                // issued labels for this fixed prefix. Its hash and issuer extension
                // are therefore identical throughout the remaining suffix block.
                // Strict loss cannot skip a tied winner or alter first-tie issuance.
                self.check_stop().map_err(CanonError::with_read_error)?;
                group
                    .permutations
                    .skip_remaining_prefix(candidate.dependency_prefix);
                self.check_stop().map_err(CanonError::with_read_error)?;
                if let Some(candidate) = group.candidate.take() {
                    group.recycle(candidate);
                }
                issuer.rewind(group.prefix);
            }
            frame = parent;
        }
    }

    /// Inspect the issuance prefix at group entry, excluding all labels added
    /// by the current candidate or any suspended descendants.
    fn refusal_group(
        &self,
        frame_ordinal: usize,
        depth: usize,
        issuer: &IdIssuer<D::Id>,
        group: &mut NDegreeGroup<D::Id>,
    ) -> RdfcGroupObservation {
        let inventory = RdfcGroupStats::at_refusal(&mut group.permutations.items);
        let empty = RdfcGroupStats {
            occurrences: 0,
            distinct: 0,
        };
        let mut labels = RdfcGroupLabels {
            canonical: empty,
            temporary: empty,
            unissued: empty,
        };
        let mut previous = None;
        for &related in &group.permutations.items {
            let stats = if self.canonical.has(related) {
                &mut labels.canonical
            } else if issuer.has_before(related, group.prefix) {
                &mut labels.temporary
            } else {
                &mut labels.unissued
            };
            stats.occurrences += 1;
            stats.distinct += usize::from(previous != Some(related));
            previous = Some(related);
        }
        RdfcGroupObservation {
            active: RdfcActiveGroup {
                frame_ordinal,
                depth,
                group: inventory,
            },
            labels,
            candidate: group
                .candidate
                .as_ref()
                .map(|candidate| RdfcCandidateProgress {
                    pending_child: candidate.pending.is_some(),
                    remaining_children: candidate.remaining(),
                }),
            has_chosen_path: group.chosen_path.is_some(),
        }
    }

    /// Consume terminal failed state, without allocating or reading the source.
    fn refusal_path(
        &self,
        at_refusal: RdfcGroupObservation,
        issuer: &IdIssuer<D::Id>,
        parents: &mut WorkList<NDegreeFrame<D::Id>, 8>,
    ) -> (RdfcActivePath, RdfcGroupObservations) {
        let mut root = at_refusal;
        let mut largest = at_refusal;
        while let Some(mut parent) = parents.pop() {
            // Every suspended frame has the active group that requested its child.
            let group = parent
                .group
                .as_mut()
                .expect("a suspended frame has an active group");
            let observation = self.refusal_group(
                self.blank_ordinal(parent.identifier),
                parents.len(),
                issuer,
                group,
            );
            if observation.active.group.occurrences > largest.active.group.occurrences
                || (observation.active.group.occurrences == largest.active.group.occurrences
                    && observation.active.depth < largest.active.depth)
            {
                largest = observation;
            }
            root = observation;
        }
        (
            RdfcActivePath::Active {
                root_group: root.active.group,
                largest_group: largest.active,
            },
            RdfcGroupObservations {
                at_refusal,
                root,
                largest,
            },
        )
    }

    /// Enter §4.8 once. Work and stop checks have the same order at every depth.
    fn n_degree_frame<S: Admission + ?Sized>(
        &self,
        identifier: D::Id,
        issuer: &IdIssuer<D::Id>,
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
        context: impl FnOnce() -> (
            RdfcSearchContext,
            RdfcActivePath,
            Option<RdfcGroupObservations>,
        ),
    ) -> Result<NDegreeFrame<D::Id>, CanonError<D::ReadError>> {
        self.charge_search(SearchEvent::RdfcFrame, context)
            .map_err(CanonError::with_read_error)?;

        // §4.8 step 3: map related-blank hash → the related blanks bearing it.
        let related = memory
            .try_scope(|memory| self.n_degree_relations(identifier, issuer, footprints, memory))?;
        Ok(NDegreeFrame {
            identifier,
            entry_count: issuer.order().len(),
            related,
            data: String::new(),
            group: None,
        })
    }

    fn n_degree_relations<S: Admission + ?Sized>(
        &self,
        identifier: D::Id,
        issuer: &IdIssuer<D::Id>,
        footprints: &memo::Footprints<D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<RelatedGroups<D::Id>, CanonError<D::ReadError>> {
        let mut paths = RelationScratch::new(
            memory,
            self.run.admit.position_paths(),
            self.run.admit.related_inventory(),
        );
        for &(_, index) in footprints.incident(identifier) {
            let comp = footprints.component(index);
            self.related_blanks(comp, identifier, issuer, &mut paths)?;
        }
        paths.finish().map_err(CanonError::Storage)
    }

    /// Collect every related blank of this component under its §4.7 hash.
    fn related_blanks<S: Admission + ?Sized>(
        &self,
        comp: Component<D::Id>,
        focus: D::Id,
        issuer: &IdIssuer<D::Id>,
        paths: &mut RelationScratch<'_, '_, D::Id, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let (s, p, o, g) = comp.slots();
        // Standard quad positions whose blanks are "related": subject, object, graph.
        // (Predicates are always IRIs / sentinels — never blank.) Blanks nested
        // inside a triple-term slot recurse with a position-path tag (RDF-1.2 ext).
        paths.begin("s")?;
        self.related_in_slot(s, &p, focus, issuer, paths)?;
        paths.begin("o")?;
        self.related_in_slot(o, &p, focus, issuer, paths)?;
        if let Some(g) = g {
            paths.begin("g")?;
            self.related_in_slot(g, &p, focus, issuer, paths)?;
        }
        Ok(())
    }

    /// Walk a slot for related blanks, each nested triple term's components under
    /// a position path.
    ///
    /// The walk runs over a work list in depth-first order: a triple term's subject
    /// is visited next, under `{position}.s`, with its predicate and object held back
    /// under `{position}.p` and `{position}.o` until the subject's whole nesting is
    /// done. A slot holding no triple term pushes nothing.
    fn related_in_slot<S: Admission + ?Sized>(
        &self,
        slot: Slot<D::Id>,
        predicate: &Slot<D::Id>,
        focus: D::Id,
        issuer: &IdIssuer<D::Id>,
        paths: &mut RelationScratch<'_, '_, D::Id, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        // The annotation-overlay graph marker carries a real graph term whose blanks
        // are "related" exactly like any graph-slot term.
        let id = match slot {
            Slot::Term(id) | Slot::AnnotationGraph(Some(id)) => id,
            Slot::Sentinel(_) | Slot::AnnotationGraph(None) => return Ok(()),
        };
        let mut next = Some((id, 0, paths.text.len()));
        while let Some((id, start, end)) = next.take().or_else(|| paths.held.pop()) {
            self.check_stop().map_err(CanonError::with_read_error)?;
            let Some(guard) = self.ds.resolve_if_ready(id) else {
                return Ok(());
            };
            match guard.term() {
                TermRef::Blank { .. } => {
                    if id != focus {
                        let h = self.hash_related_blank_node(
                            id,
                            &paths.text[start..end],
                            predicate,
                            issuer,
                        )?;
                        paths.record(h, id)?;
                    }
                }
                TermRef::Triple { s, p, o } => {
                    // Nested-triple blanks get a position path so role inside the
                    // quoted triple is distinguished (RDF-1.2 extension; never hit by
                    // the W3C suite).
                    let (o_at, o_end) = paths.child(start, end, ".o")?;
                    paths.hold((o, o_at, o_end))?;
                    let (p_at, p_end) = paths.child(start, end, ".p")?;
                    paths.hold((p, p_at, p_end))?;
                    let (s_at, s_end) = paths.child(start, end, ".s")?;
                    next = Some((s, s_at, s_end));
                }
                TermRef::Literal { .. } if matches!(self.scope, CanonScope::Rdf11) => {}
                TermRef::Literal {
                    lexical, datatype, ..
                } => {
                    // A blank embedded in a composite literal is related exactly as a
                    // blank in that slot would be. The position path gets a `.cdt`
                    // segment so the role "inside a composite value" is distinguished
                    // from the slot's own term, and the segment is label-independent,
                    // which is what canonicality requires.
                    let reservation = self.ds.reserve_workspace(0).map_err(CanonError::Read)?;
                    rendering::ScratchGrant::new(reservation).run(|memory| {
                        let related = composite_blanks(self.ds, lexical, datatype, memory)?;
                        let mut cdt_position = String::new();
                        let result = (|| -> Result<_, CanonError<D::ReadError>> {
                            for &related in &related {
                                self.check_stop().map_err(CanonError::with_read_error)?;
                                if related != focus {
                                    if cdt_position.is_empty() {
                                        memory
                                            .push_str(&mut cdt_position, &paths.text[start..end])?;
                                        memory.push_str(&mut cdt_position, ".cdt")?;
                                    }
                                    let h = self.hash_related_blank_node(
                                        related,
                                        &cdt_position,
                                        predicate,
                                        issuer,
                                    )?;
                                    if let Err(error) = paths.record(h, related) {
                                        // Leave this marker for the outer search grant.
                                        return Ok(Err(error));
                                    }
                                }
                            }
                            Ok(Ok(()))
                        })();
                        let released = memory.release_vec(related).map_err(CanonError::Storage);
                        let released_position = memory
                            .release_string(cdt_position)
                            .map_err(CanonError::Storage);
                        let recorded = result?;
                        if recorded.is_ok() {
                            released.and(released_position)?;
                        }
                        Ok(recorded)
                    })??;
                }
                TermRef::Iri(_) => {}
            }
        }
        Ok(())
    }

    /// Hash Related Blank Node (RDFC-1.0 §4.7).
    ///
    /// The input is hashed piece by piece as it is spelled, so an arbitrarily long
    /// predicate or position path costs no storage.
    ///
    /// # Errors
    /// [`CanonError::SourceInconsistent`] when the view presents a predicate that
    /// is not an IRI, or a related blank it did not present during collection.
    fn hash_related_blank_node(
        &self,
        related: D::Id,
        position: &str,
        predicate: &Slot<D::Id>,
        issuer: &IdIssuer<D::Id>,
    ) -> Result<HashHex, CanonError<D::ReadError>> {
        let mut input = RunningHash::new(self.hash);
        input.update(position.as_bytes());
        if position != "g" && !position.starts_with("g.") {
            input.update(b"<");
            self.hash_predicate_iri(predicate, &mut input)?;
            input.update(b">");
        }
        if let Some(id) = self.canonical.issued_for(related) {
            input.update(b"_:");
            input.update(id.as_bytes());
        } else if let Some(id) = issuer.issued_for(related) {
            input.update(b"_:");
            input.update(id.as_bytes());
        } else {
            // A blank that is neither issued nor collected is a view that changed
            // its dataset mid-run. Every blank this returns for later ordinal
            // lookups is issued (so was collected) or has just been found here.
            let ordinal = self
                .blanks
                .binary_search(&related)
                .map_err(|_| inconsistent())?;
            input.update(self.first_degree[ordinal].as_str().as_bytes());
        }
        Ok(input.finish())
    }

    /// Feed the IRI value of a predicate slot (a real IRI term or a sentinel) to
    /// `input`, borrowed from the sentinel table or the dataset arena: this sits
    /// inside Hash Related Blank Node, the innermost loop of the n-degree search,
    /// so it mints nothing.
    fn hash_predicate_iri(
        &self,
        predicate: &Slot<D::Id>,
        input: &mut RunningHash,
    ) -> Result<(), CanonError<D::ReadError>> {
        match predicate {
            Slot::Sentinel(iri) => input.update(iri.as_bytes()),
            Slot::Term(id) => {
                let Some(guard) = self.ds.resolve_if_ready(*id) else {
                    return Ok(());
                };
                let TermRef::Iri(iri) = guard.term() else {
                    return Err(inconsistent());
                };
                input.update(iri.as_bytes());
            }
            // `Component::slots` places only `Term` and `Sentinel` in the predicate
            // position; the annotation marker occupies the graph position.
            Slot::AnnotationGraph(_) => return Err(inconsistent()),
        }
        Ok(())
    }

    /// §4.4 step 7: serialize every component with canonical labels, sorted and
    /// deduplicated, into `sink`.
    ///
    /// A line is never held as text. Each distinct leaf is spelled once and given a
    /// number; a line is the sequence of its leaves' numbers. The numbers are
    /// ranked by their text, the sequences are sorted by rank, and only then is
    /// each line spelled again, one at a time, into a reused buffer. The module
    /// `order` states why that is the bytewise order of the lines.
    fn emit_canonical_lines<S: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, S>,
        sink: &mut dyn output::LineSink<D::ReadError>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let order::Ordered {
            symbols,
            ranked,
            lines,
            term,
            total,
            longest,
            buffers: [mut first, second],
        } = self.order_canonical_lines(memory)?;
        memory.reserve_string(&mut first, longest)?;
        memory.release_string(second)?;
        sink.begin(total)?;
        let table = ranked.table(term);
        let spelling = symbols.spelling();
        let mut written = 0usize;
        for start in lines.merged() {
            self.check_stop().map_err(CanonError::with_read_error)?;
            first.clear();
            order::spell_line(table, &lines.seq, start, |symbol, meta| {
                self.render_symbol(&spelling, symbol, meta, &mut first, memory)
            })?;
            written = written
                .checked_add(first.len())
                .filter(|&written| written <= total)
                .ok_or(CanonError::SourceInconsistent)?;
            sink.line(&first)?;
        }
        if written != total {
            return Err(CanonError::SourceInconsistent);
        }
        memory.release_string(first)?;
        lines.release(memory)?;
        ranked.release(memory)?;
        symbols.release(memory)?;
        Ok(())
    }

    /// Find, rank, order and measure every canonical line of the run, stopping
    /// before the first line is spelled for output. The two returned buffers
    /// are reserved to the longest symbol, or to the longest line when lines
    /// had to be spelled to be placed.
    fn order_canonical_lines<S: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, S>,
    ) -> Result<order::Ordered<D::Id>, CanonError<D::ReadError>> {
        let (mut symbols, mut lines) = self.discover_symbols(memory)?;
        let mut first = String::new();
        let mut second = String::new();
        memory.reserve_string(&mut first, symbols.max_len())?;
        memory.reserve_string(&mut second, symbols.max_len())?;
        let heads = order::head_keys(&symbols, memory, |symbols, memory, symbol| {
            self.head_key_of(symbols, memory, symbol, &mut first)
        })?;
        let ranked = order::rank(
            &mut symbols,
            memory,
            heads,
            |symbols, memory, a, b| {
                self.compare_symbols(symbols, memory, a, b, &mut first, &mut second)
            },
            |symbols, memory, run| self.refine_clean_iri_run(symbols, memory, run),
        )?;
        let term = symbols.rank_of(order::TERM);
        lines.remap(&symbols);
        symbols.release_meta(memory)?;
        lines.order_regular(term);
        let table = ranked.table(term);
        let spelling = symbols.spelling();
        let len_of = |rank: u32| {
            let meta = order::Meta::from_bits(table.meta[rank as usize]);
            let len = spelling.len(table.symbols[rank as usize], meta);
            // A leaf is followed by its space; a fixed symbol is its whole text.
            len + usize::from(meta.kind() != order::Kind::Fixed)
        };
        if !lines.irregular.is_empty() {
            let (_, longest) = lines.measure(term, len_of)?;
            memory.reserve_string(&mut first, longest)?;
            memory.reserve_string(&mut second, longest)?;
            lines.place_irregular(&mut first, &mut second, |seq, start, out| {
                order::spell_line(table, seq, start, |symbol, meta| {
                    self.render_symbol(&spelling, symbol, meta, out, memory)
                })
                .map(drop)
            })?;
        }
        self.check_stop().map_err(CanonError::with_read_error)?;
        let (total, longest) = lines.measure(term, len_of)?;
        self.check_stop().map_err(CanonError::with_read_error)?;
        Ok(order::Ordered {
            symbols,
            ranked,
            lines,
            term,
            total,
            longest,
            buffers: [first, second],
        })
    }

    /// Spell one symbol, a leaf with its trailing space, at `out`'s end, from what
    /// was recorded when it was found.
    ///
    /// A leaf is read from the view again, so the view must present the dataset it
    /// presented while the symbols were found: a different length is refused as
    /// [`CanonError::SourceInconsistent`], and a read that cannot complete
    /// returns the view's own latched failure.
    fn render_symbol<S: Admission + ?Sized>(
        &self,
        spelling: &order::Spelling<'_, D::Id>,
        symbol: u32,
        meta: order::Meta,
        out: &mut String,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        if meta.kind() == order::Kind::Fixed {
            return self.write_fixed(symbol, out, memory);
        }
        let before = out.len();
        if meta.arena() {
            memory.push_str(out, spelling.arena_text(symbol))?;
        } else if meta.kind() == order::Kind::Iri && meta.clean() {
            self.write_clean_iri(spelling.rep(symbol), out, memory)?;
        } else {
            let render = BlankRender::Canonical {
                issuer: &self.canonical,
            };
            match self.write_leaf(spelling.rep(symbol), render, out, memory, None)? {
                Leaf::Written(_) => {}
                Leaf::NotReady => return Err(self.latched_read_error()),
                Leaf::Triple { .. } => return Err(CanonError::SourceInconsistent),
            }
        }
        if out.len() - before != spelling.len(symbol, meta) {
            return Err(CanonError::SourceInconsistent);
        }
        memory.push_char(out, ' ')?;
        Ok(())
    }

    /// Spell a clean IRI at `out`'s end. Discovery established that nothing in
    /// it is escaped, so its spelling is the IRI between brackets; the caller's
    /// length check is the same guard `head_key_of` relies on.
    #[inline]
    fn write_clean_iri<S: Admission + ?Sized>(
        &self,
        id: D::Id,
        out: &mut String,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let Some(guard) = self.ds.resolve_if_ready(id) else {
            return Err(self.latched_read_error());
        };
        let TermRef::Iri(iri) = guard.term() else {
            return Err(CanonError::SourceInconsistent);
        };
        memory.push_char(out, '<')?;
        memory.push_str(out, iri)?;
        memory.push_char(out, '>')?;
        Ok(())
    }

    /// Spell one of the fixed symbols at `out`'s end.
    fn write_fixed<S: Admission + ?Sized>(
        &self,
        symbol: u32,
        out: &mut String,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let sentinel = match symbol {
            order::OPEN => {
                memory.push_str(out, TRIPLE_TERM_OPEN)?;
                memory.push_char(out, ' ')?;
                return Ok(());
            }
            order::CLOSE => {
                memory.push_str(out, TRIPLE_TERM_CLOSE)?;
                memory.push_char(out, ' ')?;
                return Ok(());
            }
            order::TERM => {
                memory.push_str(out, ".\n")?;
                return Ok(());
            }
            order::SENTINEL_REIFIES => SENTINEL_REIFIES,
            order::REIFIES => RDF_REIFIES,
            _ => SENTINEL_ANNOTATION_GRAPH,
        };
        memory.append_text(out, |out| write_iri_rdfc12_v3(sentinel, out))?;
        memory.push_char(out, ' ')?;
        Ok(())
    }

    /// The failure a view latched when it could not resolve a term. A view that
    /// could not resolve a term and latched nothing is refused as inconsistent.
    #[cold]
    #[inline(never)]
    fn latched_read_error(&self) -> CanonError<D::ReadError> {
        self.ds
            .read_error()
            .map_or_else(inconsistent, CanonError::Read)
    }

    /// Walk every component once, numbering each distinct leaf and recording
    /// each line as its sequence of numbers. The leaf buffer and the lookup
    /// table are released before this returns.
    fn discover_symbols<S: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, S>,
    ) -> Result<order::Discovered<D::Id>, CanonError<D::ReadError>> {
        let render = BlankRender::Canonical {
            issuer: &self.canonical,
        };
        let mut flatten = Flatten::new(self, render, memory)?;
        collect_components::<_, D::ReadError>(
            self.ds,
            self.scope,
            self.presentation,
            self.stop,
            &mut |comp| {
                self.walk_component(comp, &mut flatten, memory)?;
                flatten.check_ready()
            },
        )?;
        let Flatten {
            mut symbols,
            lines,
            leaf,
            ..
        } = flatten;
        memory.release_string(leaf)?;
        symbols.release_table(memory)?;
        Ok((symbols, lines))
    }

    /// The head key of `symbol`, read again from the source: a clean IRI is
    /// borrowed, every other symbol is spelled into `buffer`. A length other
    /// than the one recorded when the symbol was found is a source that changed
    /// between reads.
    fn head_key_of<S: Admission + ?Sized>(
        &self,
        symbols: &order::Symbols<D::Id>,
        memory: &mut Memory<'_, S>,
        symbol: u32,
        buffer: &mut String,
    ) -> Result<[u8; order::HEAD], CanonError<D::ReadError>> {
        let spelling = symbols.spelling();
        let meta = symbols.meta_of(symbol);
        if meta.kind() == order::Kind::Iri && meta.clean() {
            let Some(guard) = self.ds.resolve_if_ready(spelling.rep(symbol)) else {
                return Err(self.latched_read_error());
            };
            let TermRef::Iri(iri) = guard.term() else {
                return Err(CanonError::SourceInconsistent);
            };
            if iri.len() + 2 != spelling.len(symbol, meta) {
                return Err(CanonError::SourceInconsistent);
            }
            return Ok(order::bracketed_head_key(iri.as_bytes()));
        }
        buffer.clear();
        self.render_symbol(&spelling, symbol, meta, buffer, memory)?;
        Ok(order::head_key(buffer.as_bytes()))
    }

    /// Re-key a run of symbols whose head keys tie, so that the keys order the
    /// run and the comparator is left only the symbols whose keys still tie.
    ///
    /// Applies only when every symbol of the run is a clean IRI, whose spelling
    /// is borrowed from the source without being written. Each symbol's key
    /// becomes the [`order::HEAD`] bytes that follow the longest prefix the whole
    /// run shares, so a run whose members differ only after a long common
    /// prefix is ordered by one read of each member instead of by two reads per
    /// comparison. Returns whether the run was re-keyed; when it was not, no key
    /// has changed.
    ///
    /// # Errors
    /// The view's own failure when a member cannot be read, and
    /// [`CanonError::SourceInconsistent`] for a member whose length differs from
    /// the one recorded when it was found.
    fn refine_clean_iri_run<S: Admission + ?Sized>(
        &self,
        symbols: &order::Symbols<D::Id>,
        _memory: &mut Memory<'_, S>,
        run: &mut [order::Head],
    ) -> Result<bool, CanonError<D::ReadError>> {
        let clean_iri = |symbol: u32| {
            let meta = symbols.meta_of(symbol);
            meta.kind() == order::Kind::Iri && meta.clean()
        };
        if run.is_empty() || !run.iter().all(|head| clean_iri(head.1)) {
            return Ok(false);
        }
        let spelling = symbols.spelling();
        let read = |symbol: u32| -> Result<_, CanonError<D::ReadError>> {
            let Some(guard) = self.ds.resolve_if_ready(spelling.rep(symbol)) else {
                return Err(self.latched_read_error());
            };
            Ok(guard)
        };
        let anchor = read(run[0].1)?;
        let TermRef::Iri(anchor_iri) = anchor.term() else {
            return Err(CanonError::SourceInconsistent);
        };
        let mut shared = anchor_iri.len();
        for head in &*run {
            let guard = read(head.1)?;
            let TermRef::Iri(iri) = guard.term() else {
                return Err(CanonError::SourceInconsistent);
            };
            if iri.len() + 2 != spelling.len(head.1, symbols.meta_of(head.1)) {
                return Err(CanonError::SourceInconsistent);
            }
            shared = shared.min(purrdf_deflate::common_prefix_len(
                anchor_iri.as_bytes(),
                iri.as_bytes(),
            ));
        }
        // The spelling is `<` and then the IRI, so the first byte that can differ
        // is one past the shared IRI bytes.
        let offset = shared + 1;
        for head in run {
            let guard = read(head.1)?;
            let TermRef::Iri(iri) = guard.term() else {
                return Err(CanonError::SourceInconsistent);
            };
            if iri.len() + 2 != spelling.len(head.1, symbols.meta_of(head.1)) {
                return Err(CanonError::SourceInconsistent);
            }
            head.0 = order::bracketed_key_at(iri.as_bytes(), offset);
        }
        Ok(true)
    }

    /// Order two symbols by their full spellings: by first-byte class when the
    /// classes differ, else within the class.
    fn compare_symbols<S: Admission + ?Sized>(
        &self,
        symbols: &order::Symbols<D::Id>,
        memory: &mut Memory<'_, S>,
        a: u32,
        b: u32,
        first: &mut String,
        second: &mut String,
    ) -> Result<Ordering, CanonError<D::ReadError>> {
        let (class_a, class_b) = (
            order::first_byte_class(a, symbols.meta_of(a)),
            order::first_byte_class(b, symbols.meta_of(b)),
        );
        if class_a != class_b {
            return Ok(class_a.cmp(&class_b));
        }
        self.compare_within_class(symbols, memory, a, b, first, second)
    }

    /// Order two symbols whose spellings start with the same byte: the borrowed
    /// IRIs when both are IRIs written between angle brackets unchanged, else
    /// comparator C.
    fn compare_within_class<S: Admission + ?Sized>(
        &self,
        symbols: &order::Symbols<D::Id>,
        memory: &mut Memory<'_, S>,
        a: u32,
        b: u32,
        first: &mut String,
        second: &mut String,
    ) -> Result<Ordering, CanonError<D::ReadError>> {
        let (meta_a, meta_b) = (symbols.meta_of(a), symbols.meta_of(b));
        let clean_iri = |meta: order::Meta| meta.kind() == order::Kind::Iri && meta.clean();
        if clean_iri(meta_a) && clean_iri(meta_b) {
            return self.compare_clean_iris(symbols, a, b);
        }
        self.compare_text(symbols, memory, a, b, first, second)
    }

    /// Two IRIs spelled `<iri>` with nothing escaped compare as `iri` followed by
    /// `>`: the text after the bracket is the IRI and its closing bracket, and
    /// the space after each is equal. The IRIs are borrowed from the source, not
    /// copied; one whose length differs from the length recorded for it is a
    /// source that changed between reads.
    fn compare_clean_iris(
        &self,
        symbols: &order::Symbols<D::Id>,
        a: u32,
        b: u32,
    ) -> Result<Ordering, CanonError<D::ReadError>> {
        let spelling = symbols.spelling();
        let (Some(guard_a), Some(guard_b)) = (
            self.ds.resolve_if_ready(spelling.rep(a)),
            self.ds.resolve_if_ready(spelling.rep(b)),
        ) else {
            return Err(self.latched_read_error());
        };
        let (TermRef::Iri(iri_a), TermRef::Iri(iri_b)) = (guard_a.term(), guard_b.term()) else {
            return Err(CanonError::SourceInconsistent);
        };
        for (symbol, iri) in [(a, iri_a), (b, iri_b)] {
            if iri.len() + 2 != spelling.len(symbol, symbols.meta_of(symbol)) {
                return Err(CanonError::SourceInconsistent);
            }
        }
        Ok(order::cmp_bracketed(iri_a.as_bytes(), iri_b.as_bytes()))
    }

    /// Comparator C: the bytes of the two symbols' spellings, each read again
    /// from the source into `first` and `second`.
    fn compare_text<S: Admission + ?Sized>(
        &self,
        symbols: &order::Symbols<D::Id>,
        memory: &mut Memory<'_, S>,
        a: u32,
        b: u32,
        first: &mut String,
        second: &mut String,
    ) -> Result<Ordering, CanonError<D::ReadError>> {
        let spelling = symbols.spelling();
        first.clear();
        second.clear();
        self.render_symbol(&spelling, a, symbols.meta_of(a), first, memory)?;
        self.render_symbol(&spelling, b, symbols.meta_of(b), second, memory)?;
        Ok(first.as_bytes().cmp(second.as_bytes()))
    }

    /// Write one component as a canonical N-Quads line (`s p o [g] .\n`).
    fn write_component<S: Admission + ?Sized>(
        &self,
        comp: Component<D::Id>,
        render: BlankRender<'_, D::Id>,
        out: &mut String,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.walk_component(
            comp,
            &mut TextAtoms {
                state: self,
                render,
                out,
            },
            memory,
        )
    }

    /// Walk one component's spelling atom by atom: the single control flow of a
    /// canonical line, whatever the caller does with its atoms. The caller's
    /// [`Atoms`] receive, in order, the quad slots with a separator between each,
    /// a triple term as `open`, its three terms with a separator after each, then
    /// `close`, and `end` after the last slot.
    ///
    /// Stop polls are made here and nowhere else, so every consumer of a
    /// component's spelling is polled identically: once per slot, once per held
    /// step of a triple term, and, inside [`write_leaf`](Self::write_leaf), once
    /// per literal.
    fn walk_component<S: Admission + ?Sized, A: Atoms<D>>(
        &self,
        comp: Component<D::Id>,
        atoms: &mut A,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let (s, p, o, g) = comp.slots();
        self.walk_slot(s, atoms, memory)?;
        atoms.separator(memory)?;
        self.walk_slot(p, atoms, memory)?;
        atoms.separator(memory)?;
        self.walk_slot(o, atoms, memory)?;
        if let Some(g) = g {
            atoms.separator(memory)?;
            self.walk_slot(g, atoms, memory)?;
        }
        atoms.end(memory)
    }

    fn walk_slot<S: Admission + ?Sized, A: Atoms<D>>(
        &self,
        slot: Slot<D::Id>,
        atoms: &mut A,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.check_stop().map_err(CanonError::with_read_error)?;
        match slot {
            Slot::Sentinel(iri) => atoms.sentinel(iri, memory)?,
            Slot::Term(id) => self.walk_term(id, atoms, memory)?,
            Slot::AnnotationGraph(g) => {
                // `None`: bare annotation sentinel — byte-identical to the pre-graph
                // form. `Some(g)`: sentinel then the graph term, so a named-graph
                // annotation stays lossless and never collides with a genuine quad
                // (which never carries two graph tokens). Not re-parsed — this string
                // is only hashed / byte-compared as the canonical oracle.
                atoms.sentinel(SENTINEL_ANNOTATION_GRAPH, memory)?;
                if let Some(g) = g {
                    atoms.separator(memory)?;
                    self.walk_term(g, atoms, memory)?;
                }
            }
        }
        Ok(())
    }

    /// Walk a term in canonical N-Quads order. Literal lexical forms / datatypes /
    /// language / direction are emitted **verbatim** (never normalized), with one
    /// exception that is not a normalization: a composite (`cdt:List` /
    /// `cdt:Map`) literal's embedded `BLANK_NODE_LABEL` tokens are rendered
    /// through `render`, exactly as the same blank node written as a term is.
    ///
    /// Without that the canonical form would still carry the INPUT labels of
    /// blank nodes that happen to live inside a literal, so two isomorphic
    /// datasets would serialize differently and the oracle would report a false
    /// negative. Every other byte of the lexical form is untouched.
    ///
    /// A triple term is walked over a work list: its `open` at once, then its
    /// subject next, with the separators, the predicate, the object and the
    /// `close` held back in that order until the subject's whole nesting is
    /// walked. A term that is not a triple term hands its one leaf to the atoms.
    fn walk_term<S: Admission + ?Sized, A: Atoms<D>>(
        &self,
        id: D::Id,
        atoms: &mut A,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        enum Step<Id> {
            Term(Id),
            Separator,
            Close,
        }
        let mut held: WorkList<Step<D::Id>, 8> = WorkList::new();
        let mut next = Some(Step::Term(id));
        while let Some(step) = next.take().or_else(|| held.pop()) {
            self.check_stop().map_err(CanonError::with_read_error)?;
            let id = match step {
                Step::Separator => {
                    atoms.separator(memory)?;
                    continue;
                }
                Step::Close => {
                    atoms.close(memory)?;
                    continue;
                }
                Step::Term(id) => id,
            };
            match atoms.leaf(id, memory)? {
                Leaf::Written(_) => {}
                Leaf::NotReady => {
                    held.release_admitted(memory)?;
                    return Ok(());
                }
                Leaf::Triple { s, p, o } => {
                    // RDF-1.2 triple term: `<<( <s> <p> <o> )>>` (the RDF 1.2
                    // N-Quads form).
                    atoms.open(memory)?;
                    for step in [
                        Step::Close,
                        Step::Separator,
                        Step::Term(o),
                        Step::Separator,
                        Step::Term(p),
                        Step::Separator,
                    ] {
                        held.try_push_admitted(step, memory)?;
                    }
                    next = Some(Step::Term(s));
                }
            }
        }
        held.release_admitted(memory)?;
        Ok(())
    }

    /// Write one non-triple term's bytes at `out`'s end, or say what else it is.
    ///
    /// The one body of a leaf's spelling. It makes no stop poll of its own.
    /// With a `between` hook it spells a term as it is found: a composite literal
    /// has its blank labels rewritten, and the hook is called once, after that
    /// rendering and before the datatype is read, which is where a literal has
    /// always been polled. Without one it spells a term already known, reading the
    /// lexical form as it is, because a rewritten literal was kept when it was
    /// found. It allocates only through `memory`, and only when `out` lacks
    /// capacity.
    fn write_leaf<S: Admission + ?Sized>(
        &self,
        id: D::Id,
        render: BlankRender<'_, D::Id>,
        out: &mut String,
        memory: &mut Memory<'_, S>,
        between: Option<&mut dyn FnMut() -> Result<(), CanonError<D::ReadError>>>,
    ) -> Result<Leaf<D::Id>, CanonError<D::ReadError>> {
        let Some(guard) = self.ds.resolve_if_ready(id) else {
            return Ok(Leaf::NotReady);
        };
        self.write_term(id, guard.term(), render, out, memory, between)
    }

    /// Write the term `id` resolves to, already read as `term`, at `out`'s end:
    /// the body of [`write_leaf`](Self::write_leaf) for a caller that has the
    /// term in hand.
    fn write_term<S: Admission + ?Sized>(
        &self,
        id: D::Id,
        term: TermRef<'_, D::Id>,
        render: BlankRender<'_, D::Id>,
        out: &mut String,
        memory: &mut Memory<'_, S>,
        between: Option<&mut dyn FnMut() -> Result<(), CanonError<D::ReadError>>>,
    ) -> Result<Leaf<D::Id>, CanonError<D::ReadError>> {
        match term {
            TermRef::Iri(iri) => {
                let before = out.len();
                memory.append_text(out, |out| {
                    if matches!(self.scope, CanonScope::Rdf11) {
                        purrdf_lex::term_syntax::write_iri(iri, out);
                    } else {
                        write_iri_rdfc12_v3(iri, out);
                    }
                })?;
                // Every escape lengthens the text, so exactly `<` and `>` around
                // the unchanged IRI means nothing was escaped.
                let clean = out.len() - before == iri.len() + 2;
                Ok(Leaf::Written(LeafKind::Iri { clean }))
            }
            TermRef::Blank { .. } => {
                let Some(label) = render.label(id) else {
                    return Err(inconsistent());
                };
                memory.append_text(out, |out| write_blank(label, out))?;
                Ok(Leaf::Written(LeafKind::Blank))
            }
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let strict = matches!(self.scope, CanonScope::Rdf11);
                let rendered = if between.is_some() && !strict {
                    self.render_composite_lexical(lexical, datatype, render, memory)?
                } else {
                    Cow::Borrowed(lexical)
                };
                if let Some(between) = between {
                    between()?;
                }
                let Some(datatype_guard) = self.ds.resolve_if_ready(datatype) else {
                    if let Cow::Owned(rendered) = rendered {
                        memory.release_string(rendered)?;
                    }
                    return Ok(Leaf::NotReady);
                };
                let TermRef::Iri(dt) = datatype_guard.term() else {
                    // A caller-implemented view can name a non-IRI datatype.
                    return Err(refuse_inconsistent_datatype(rendered, memory));
                };
                memory.append_text(out, |out| {
                    if strict {
                        purrdf_lex::term_syntax::write_literal(&rendered, dt, language, None, out);
                        return;
                    }
                    write_literal_rdfc12_v3(
                        &rendered,
                        dt,
                        language,
                        direction.map(crate::RdfTextDirection::as_str),
                        out,
                    );
                })?;
                let rewritten = matches!(rendered, Cow::Owned(_));
                if let Cow::Owned(rendered) = rendered {
                    memory.release_string(rendered)?;
                }
                Ok(Leaf::Written(LeafKind::Literal { rewritten }))
            }
            TermRef::Triple { s, p, o } => Ok(Leaf::Triple { s, p, o }),
        }
    }

    /// A composite literal's lexical form with every embedded blank label
    /// replaced by the label `render` issues for that node; any other lexical
    /// form, borrowed unchanged.
    fn render_composite_lexical<'l, S: Admission + ?Sized>(
        &self,
        lexical: &'l str,
        datatype: D::Id,
        render: BlankRender<'_, D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<Cow<'l, str>, CanonError<D::ReadError>> {
        let Some(guard) = self.ds.resolve_if_ready(datatype) else {
            return Ok(Cow::Borrowed(lexical));
        };
        let TermRef::Iri(iri) = guard.term() else {
            return Ok(Cow::Borrowed(lexical));
        };
        let unissued = std::cell::Cell::new(false);
        let rewritten = crate::cdt_blank::rewrite_cdt_blank_terms_with_memory(
            lexical,
            iri,
            &mut |label, memory| {
                let (label, scope) = crate::blank_label::decode_blank_label_with_memory(
                    label,
                    crate::blank_label::LabelAlphabet::BlankNodeLabel,
                    memory,
                )?;
                let label = match label {
                    Cow::Borrowed(label) => memory.string(label)?,
                    Cow::Owned(label) => label,
                };
                let lookup = TermValue::Blank { label, scope };
                let id = self.ds.term_id_if_ready(&lookup);
                let TermValue::Blank { label, .. } = lookup else {
                    // `lookup` is the `Blank` built above and was only borrowed since.
                    unreachable!("the blank lookup was constructed above")
                };
                memory.release_string(label)?;
                let Some(id) = id else {
                    return Ok(None);
                };
                let Some(label) = render.label(id) else {
                    // Left unchanged here; the caller refuses the whole literal.
                    unissued.set(true);
                    return Ok(None);
                };
                let mut replacement = String::new();
                memory.push_str(&mut replacement, "_:")?;
                memory.push_str(&mut replacement, label)?;
                Ok(Some(replacement))
            },
            memory,
        )?;
        if unissued.get() {
            if let Cow::Owned(text) = rewritten {
                memory.release_string(text)?;
            }
            return Err(inconsistent());
        }
        Ok(rewritten)
    }
}

/// What a term turned out to be when its leaf was asked for.
enum Leaf<Id> {
    /// The term's bytes were appended.
    Written(LeafKind),
    /// The view could not resolve the term; its failure is latched on the view.
    NotReady,
    /// A triple term, whose three components are walked instead. Nothing was written.
    Triple { s: Id, p: Id, o: Id },
}

/// What kind of term a written leaf is, with what the writer learned about it.
#[derive(Clone, Copy)]
enum LeafKind {
    /// An IRI; `clean` when nothing was escaped, so its bytes are `<` + the IRI + `>`.
    Iri {
        clean: bool,
    },
    Blank,
    /// A literal; `rewritten` when a composite lexical form had blank labels replaced.
    Literal {
        rewritten: bool,
    },
}

/// The atoms of one component's canonical spelling, in the order
/// [`CanonState::walk_component`] produces them. An implementor decides what an
/// atom becomes: text, or a symbol of a line.
trait Atoms<D: DatasetView> {
    /// `<<(` and the space after it, opening a triple term.
    fn open<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>>;
    /// `)>>`, closing a triple term.
    fn close<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>>;
    /// A fixed IRI that has no term id.
    fn sentinel<S: Admission + ?Sized>(
        &mut self,
        iri: &'static str,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>>;
    /// One term, which may turn out to be a triple term and then writes nothing.
    fn leaf<S: Admission + ?Sized>(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, S>,
    ) -> Result<Leaf<D::Id>, CanonError<D::ReadError>>;
    /// The single space between two atoms of a line.
    fn separator<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>>;
    /// ` .\n`, ending a line.
    fn end<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>>;
}

/// A component's canonical line as text, exactly as the quad is spelled.
struct TextAtoms<'a, 'o, D: DatasetView> {
    state: &'a CanonState<'a, D>,
    render: BlankRender<'a, D::Id>,
    out: &'o mut String,
}

impl<D: DatasetView> Atoms<D> for TextAtoms<'_, '_, D> {
    fn open<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        memory.push_str(self.out, TRIPLE_TERM_OPEN)?;
        memory.push_char(self.out, ' ')?;
        Ok(())
    }

    fn close<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        memory.push_str(self.out, TRIPLE_TERM_CLOSE)?;
        Ok(())
    }

    fn sentinel<S: Admission + ?Sized>(
        &mut self,
        iri: &'static str,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        memory.append_text(self.out, |out| write_iri_rdfc12_v3(iri, out))?;
        Ok(())
    }

    fn leaf<S: Admission + ?Sized>(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, S>,
    ) -> Result<Leaf<D::Id>, CanonError<D::ReadError>> {
        let state = self.state;
        state.write_leaf(
            id,
            self.render,
            self.out,
            memory,
            Some(&mut || state.check_stop().map_err(CanonError::with_read_error)),
        )
    }

    fn separator<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        memory.push_char(self.out, ' ')?;
        Ok(())
    }

    fn end<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        memory.push_str(self.out, " .\n")?;
        Ok(())
    }
}

/// A component's canonical line as a sequence of symbol numbers, one per distinct
/// leaf text, found as the walker produces the atoms.
struct Flatten<'a, D: DatasetView> {
    state: &'a CanonState<'a, D>,
    render: BlankRender<'a, D::Id>,
    symbols: order::Symbols<D::Id>,
    lines: order::Lines,
    /// The bytes of the leaf being found; reused for every new leaf.
    leaf: String,
    line_start: usize,
    /// Whether every symbol of the line so far is aligned.
    line_regular: bool,
    /// A leaf could not be read; its failure is latched on the view.
    not_ready: bool,
}

impl<'a, D: DatasetView> Flatten<'a, D> {
    fn new<S: Admission + ?Sized>(
        state: &'a CanonState<'a, D>,
        render: BlankRender<'a, D::Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, CanonError<D::ReadError>> {
        let mut symbols = order::Symbols::new();
        let mut leaf = String::new();
        for (symbol, sentinel) in [
            (order::OPEN, None),
            (order::CLOSE, None),
            (order::TERM, None),
            (order::SENTINEL_REIFIES, Some(SENTINEL_REIFIES)),
            (order::REIFIES, Some(RDF_REIFIES)),
            (order::SENTINEL_ANNOTATION, Some(SENTINEL_ANNOTATION_GRAPH)),
        ] {
            leaf.clear();
            state.write_fixed(symbol, &mut leaf, memory)?;
            // `<`, the IRI, `>` and the space: nothing was escaped.
            let clean = sentinel.is_some_and(|iri| leaf.len() == iri.len() + 3);
            let aligned = order::is_one_token(leaf.as_bytes());
            symbols.push_fixed(leaf.len(), clean, aligned, memory)?;
        }
        Ok(Self {
            state,
            render,
            symbols,
            lines: order::Lines::new(),
            leaf,
            line_start: 0,
            line_regular: true,
            not_ready: false,
        })
    }

    /// Fail with the view's own error if any leaf of the last component was unreadable.
    fn check_ready(&self) -> Result<(), CanonError<D::ReadError>> {
        if self.not_ready {
            Err(self.state.latched_read_error())
        } else {
            Ok(())
        }
    }

    fn push_symbol<S: Admission + ?Sized>(
        &mut self,
        symbol: u32,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.line_regular &= self.symbols.meta_of(symbol).aligned();
        order::push_bounded(memory, &mut self.lines.seq, symbol)?;
        Ok(())
    }
}

impl<D: DatasetView> Atoms<D> for Flatten<'_, D> {
    fn open<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.push_symbol(order::OPEN, memory)
    }

    fn close<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.push_symbol(order::CLOSE, memory)
    }

    fn sentinel<S: Admission + ?Sized>(
        &mut self,
        iri: &'static str,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let symbol = if iri == SENTINEL_REIFIES {
            order::SENTINEL_REIFIES
        } else if iri == RDF_REIFIES {
            order::REIFIES
        } else {
            order::SENTINEL_ANNOTATION
        };
        self.push_symbol(symbol, memory)
    }

    fn leaf<S: Admission + ?Sized>(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, S>,
    ) -> Result<Leaf<D::Id>, CanonError<D::ReadError>> {
        let state = self.state;
        if let Some(symbol) = self.symbols.find(id) {
            let meta = self.symbols.meta_of(symbol);
            let kind = match meta.kind() {
                order::Kind::Iri | order::Kind::Fixed => LeafKind::Iri {
                    clean: meta.clean(),
                },
                order::Kind::Blank => LeafKind::Blank,
                order::Kind::Literal => {
                    // A literal is polled once whenever it is met, so a repeated
                    // one costs the stop poll it has always cost.
                    state.check_stop().map_err(CanonError::with_read_error)?;
                    LeafKind::Literal {
                        rewritten: meta.arena(),
                    }
                }
            };
            self.push_symbol(symbol, memory)?;
            return Ok(Leaf::Written(kind));
        }
        let Some(guard) = state.ds.resolve_if_ready(id) else {
            self.not_ready = true;
            return Ok(Leaf::NotReady);
        };
        let term = guard.term();
        if let TermRef::Iri(iri) = term
            && purrdf_lex::iri_escape::find_first_candidate(iri.as_bytes()).is_none()
        {
            // No byte of the IRI is a candidate for escaping, so its spelling is
            // the IRI between brackets: number it without writing it.
            let (symbol, _) = self.symbols.push_clean_iri(id, iri.len(), memory)?;
            self.push_symbol(symbol, memory)?;
            return Ok(Leaf::Written(LeafKind::Iri { clean: true }));
        }
        self.leaf.clear();
        let written = state.write_term(
            id,
            term,
            self.render,
            &mut self.leaf,
            memory,
            Some(&mut || state.check_stop().map_err(CanonError::with_read_error)),
        )?;
        let kind = match written {
            Leaf::Written(kind) => kind,
            Leaf::NotReady => {
                self.not_ready = true;
                return Ok(Leaf::NotReady);
            }
            triple @ Leaf::Triple { .. } => return Ok(triple),
        };
        let (class, clean, rewritten) = match kind {
            LeafKind::Iri { clean } => (order::Kind::Iri, clean, false),
            LeafKind::Blank => (order::Kind::Blank, false, false),
            LeafKind::Literal { rewritten } => (order::Kind::Literal, false, rewritten),
        };
        let (symbol, _) = self
            .symbols
            .push_leaf(id, class, clean, rewritten, &self.leaf, memory)?;
        self.push_symbol(symbol, memory)?;
        Ok(Leaf::Written(kind))
    }

    fn separator<S: Admission + ?Sized>(
        &mut self,
        _: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        Ok(())
    }

    fn end<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        self.push_symbol(order::TERM, memory)?;
        if self.line_regular {
            order::push_bounded(memory, &mut self.lines.starts, self.line_start)?;
        } else {
            order::push_bounded(memory, &mut self.lines.irregular, (self.line_start, 0))?;
        }
        self.line_start = self.lines.seq.len();
        self.line_regular = true;
        Ok(())
    }
}

/// Compare emitted `_:label` pieces by their two possible concatenations.
/// Plain label order is insufficient: `_:b10_:b1` precedes `_:b1_:b10`.
fn fixed_label_order(left: &str, right: &str) -> Ordering {
    // The first "_:" is common to both concatenations.
    left.bytes()
        .chain(b"_:".iter().copied())
        .chain(right.bytes())
        .cmp(
            right
                .bytes()
                .chain(b"_:".iter().copied())
                .chain(left.bytes()),
        )
}

/// The refusal of a source that contradicts itself. Out of line so the
/// engine's hot paths carry a call, not the construction.
#[cold]
#[inline(never)]
const fn inconsistent<E>() -> CanonError<E> {
    CanonError::SourceInconsistent
}

/// Refuse a literal whose datatype is not an IRI, returning the lexical form's
/// admitted storage first. Out of line like [`inconsistent`].
#[cold]
#[inline(never)]
fn refuse_inconsistent_datatype<E, S: Admission + ?Sized>(
    rendered: Cow<'_, str>,
    memory: &mut Memory<'_, S>,
) -> CanonError<E> {
    if let Cow::Owned(rendered) = rendered
        && let Err(error) = memory.release_string(rendered)
    {
        return CanonError::Storage(error);
    }
    CanonError::SourceInconsistent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdfStoreCapabilities;
    use crate::dataset_view::ViewOperationStatus;
    use crate::ir::RdfDatasetBuilder;
    use crate::{RdfLiteral, RdfTextDirection};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    /// One blank node's first-degree hash through its own scratch account.
    fn first_degree_of<D: DatasetView>(
        state: &CanonState<'_, D>,
        blank: D::Id,
        footprints: &memo::Footprints<D::Id>,
    ) -> Result<HashHex, CanonError<D::ReadError>> {
        let mut storage = purrdf_lex::allocation::Resident;
        let mut memory = Memory::new(&mut storage);
        memory.try_scope(|memory| {
            let mut lines = rendering::LineArena::default();
            let hash = state.hash_first_degree(blank, footprints, &mut lines, memory)?;
            lines.release(memory).map_err(CanonError::Storage)?;
            Ok(hash)
        })
    }

    fn iri(b: &mut RdfDatasetBuilder, n: &str) -> TermId {
        b.intern_iri(&format!("http://example.org/{n}")).unwrap()
    }

    fn canon(ds: &RdfDataset) -> Canonicalized {
        try_canonicalize(
            ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap()
    }

    #[test]
    fn all_ground_fast_path_sorts_quads() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o1, o2) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o1"),
            iri(&mut b, "o2"),
        );
        b.push_quad(s, p, o2, None).unwrap();
        b.push_quad(s, p, o1, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert_eq!(
            canon(&ds).nquads(),
            "<http://example.org/s> <http://example.org/p> <http://example.org/o1> .\n\
             <http://example.org/s> <http://example.org/p> <http://example.org/o2> .\n"
        );
        assert!(
            try_canonicalize(
                &ds,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .label_count()
                == 0,
            "no blanks → no labels"
        );
    }

    // -----------------------------------------------------------------------
    // Reserved vocabulary: the overlay's sentinels cannot be forged from input,
    // and the overlay's OWN lowered shapes fold back instead of being refused
    // -----------------------------------------------------------------------

    /// The shape the refusal rule used to stop, and what it means now.
    ///
    /// Dataset A carries a genuine reifier, which the overlay lowers to a row spelled
    /// `r <urn:purrdf:rdfc:reifies> <<(…)>>`. Dataset B carries no reifier at all — it
    /// simply ASSERTS that row as an ordinary quad. That is not two structures sharing
    /// one digest, it is one structure written two ways: B's quad denotes exactly the
    /// binding A declares, so the two carry the same content and sharing a digest is
    /// the lossless overlay working, not a collision. Canonicalization folds B's quad
    /// back into the statement layer and the pair co-canonicalizes, byte for byte.
    ///
    /// The assertion is deliberately two-sided. It is not enough that B is admitted:
    /// the test also confirms A's bytes still travel through the sentinel, so it fails
    /// if the lowering is ever changed in a way that makes the fixture stop exercising
    /// the fold at all — a test that passed because it stopped testing anything would
    /// be worse than no test. What the refusal rule still stops — a quad that is NOT
    /// in the emitted shape — is pinned by the twins below.
    #[test]
    fn a_literally_asserted_sentinel_row_folds_into_the_reifier_it_denotes() {
        // A: a genuine reifier.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier(r, triple).unwrap();
        let genuine = b.freeze().expect("valid");
        let lowered_owner = canon(&genuine);
        let lowered = lowered_owner.nquads();
        assert!(
            lowered.contains("<urn:purrdf:rdfc:reifies>"),
            "the fixture must actually exercise the lowering: {lowered}"
        );

        // B: no reifier — the lowered row asserted literally as an ordinary quad.
        let mut b = RdfDatasetBuilder::new();
        let (s, o, r) = (iri(&mut b, "s"), iri(&mut b, "o"), iri(&mut b, "r"));
        let pred = iri(&mut b, "p");
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let spelled = b.freeze().expect("valid");
        assert_eq!(
            spelled.reifier_quads().count(),
            0,
            "B must carry no statement layer of its own — the quad IS the input"
        );

        let folded = try_canonicalize(
            &spelled,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("the emitted shape must fold, not refuse");
        assert_eq!(
            folded.nquads(),
            lowered,
            "the spelled row and the row it spells must canonicalize to the same bytes"
        );

        // C: the same dataset with the row spelled BOTH ways. One row, held twice, is
        // still one row — so the bytes may not move, and in particular the duplicate
        // may not be counted twice.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let both = b.freeze().expect("valid");
        assert_eq!(
            try_canonicalize(
                &both,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .expect("a row spelled both ways must fold, not refuse")
            .nquads(),
            lowered,
            "spelling one row twice must not change the canonical form"
        );
    }

    /// The rule is over the NAMESPACE, not over the two sentinel spellings. An IRI
    /// nobody has minted yet is refused just the same, so growing the overlay cannot
    /// silently reopen the hole.
    #[test]
    fn any_iri_in_the_reserved_namespace_is_refused_not_only_the_two_sentinels() {
        let mut b = RdfDatasetBuilder::new();
        let (s, o) = (iri(&mut b, "s"), iri(&mut b, "o"));
        let unminted = b
            .intern_iri("urn:purrdf:rdfc:no-such-sentinel-exists-yet")
            .unwrap();
        b.push_quad(s, unminted, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                try_canonicalize(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "an unminted name in the reserved namespace must still be refused"
        );
    }

    /// Every position, including the two an attacker reaches only through nesting:
    /// inside a triple term, and inside a literal's datatype slot.
    #[test]
    fn the_reserved_namespace_is_refused_in_every_position() {
        let sentinel = SENTINEL_ANNOTATION_GRAPH;

        // Subject / predicate / object / graph, each in turn.
        for position in [
            TermPosition::Subject,
            TermPosition::Predicate,
            TermPosition::Object,
            TermPosition::Graph,
        ] {
            // A LONE annotation sentinel in the graph slot is the overlay's own
            // default-graph annotation row and folds back (see the fold tests), so
            // probing the position rule with it THERE would be probing the fold
            // instead. Every position is still probed — this one with a reserved name
            // the overlay does not lower into, which is the position rule itself.
            let probe = if position == TermPosition::Graph {
                "urn:purrdf:rdfc:not-a-sentinel"
            } else {
                sentinel
            };
            let mut b = RdfDatasetBuilder::new();
            let (s, pred, o, g) = (
                iri(&mut b, "s"),
                iri(&mut b, "p"),
                iri(&mut b, "o"),
                iri(&mut b, "g"),
            );
            let bad = b.intern_iri(probe).unwrap();
            match position {
                TermPosition::Subject => b.push_quad(bad, pred, o, None).unwrap(),
                TermPosition::Predicate => b.push_quad(s, bad, o, None).unwrap(),
                TermPosition::Object => b.push_quad(s, pred, bad, None).unwrap(),
                TermPosition::Graph => b.push_quad(s, pred, o, Some(bad)).unwrap(),
            }
            let _ = g;
            let ds = b.freeze().expect("valid");
            match try_canonicalize(
                &ds,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
            ) {
                Err(CanonError::ReservedVocabulary(err)) => {
                    assert_eq!(
                        err.position(),
                        position,
                        "position must be reported exactly"
                    );
                    assert_eq!(err.iri(), probe);
                }
                other => panic!("{position:?} must be refused; got {other:?}"),
            }
        }

        // Nested inside a triple term: reported at the slot the triple term occupies.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let bad = b.intern_iri(sentinel).unwrap();
        let quoted = b.intern_triple(s, bad, o).unwrap();
        b.push_quad(s, pred, quoted, None).unwrap();
        let ds = b.freeze().expect("valid");
        match try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => {
                assert_eq!(err.position(), TermPosition::Object);
                assert_eq!(err.iri(), sentinel);
            }
            other => panic!("a nested reserved IRI must be refused; got {other:?}"),
        }

        // Inside a literal's datatype. The overlay never lowers a sentinel here, so
        // this position is safe today — it is swept anyway, because a rule with a
        // carve-out for whichever position happens to be harmless is one no consumer
        // can audit, and tomorrow's overlay may not leave it harmless.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred) = (iri(&mut b, "s"), iri(&mut b, "p"));
        let lit = b.intern_literal(RdfLiteral::typed("5", sentinel)).unwrap();
        b.push_quad(s, pred, lit, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                try_canonicalize(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "a reserved IRI in a datatype slot must be refused"
        );
    }

    /// Which violation is NAMED must not depend on statement order, because statement
    /// order is interning order and two backends holding the same dataset need not
    /// agree on it. The refusal was always total; this pins the diagnostic.
    #[test]
    fn the_reported_violation_is_the_least_one_not_the_first_encountered() {
        let build = |reverse: bool| {
            let mut b = RdfDatasetBuilder::new();
            let (s, pred, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
            let bad_subject = b.intern_iri("urn:purrdf:rdfc:zzz").unwrap();
            let bad_object = b.intern_iri("urn:purrdf:rdfc:aaa").unwrap();
            let rows: [(TermId, TermId, TermId); 2] =
                [(bad_subject, pred, o), (s, pred, bad_object)];
            let order: [usize; 2] = if reverse { [1, 0] } else { [0, 1] };
            for i in order {
                let (a, c, d) = rows[i];
                b.push_quad(a, c, d, None).unwrap();
            }
            b.freeze().expect("valid")
        };

        let forward = try_canonicalize(
            &build(false),
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect_err("refused");
        let reversed = try_canonicalize(
            &build(true),
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect_err("refused");
        assert_eq!(
            forward, reversed,
            "the named violation must not depend on statement order"
        );
        match forward {
            // Subject sorts before Object, so the subject occurrence wins even though
            // its IRI ("zzz") sorts after the object's ("aaa") — position is the
            // primary key, which is what makes the answer independent of both orders.
            CanonError::ReservedVocabulary(err) => {
                assert_eq!(err.position(), TermPosition::Subject);
                assert_eq!(err.iri(), "urn:purrdf:rdfc:zzz");
            }
            other => panic!("expected a reserved-vocabulary refusal; got {other:?}"),
        }
    }

    /// The sweep runs BEFORE the poison budget, so a dataset that is both inadmissible
    /// and pathologically symmetric is refused for the reason that makes it dangerous
    /// — and refused without spending the budget to find out.
    #[test]
    fn reserved_vocabulary_is_reported_ahead_of_the_poison_budget() {
        let mut b = RdfDatasetBuilder::new();
        let pred = iri(&mut b, "p");
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        // A wide symmetric blank ring: every blank has identical first-degree
        // structure, which is what drives the n-degree search.
        let blanks: Vec<TermId> = (0..24)
            .map(|i| b.intern_blank(&format!("b{i}"), BlankScope(0)).unwrap())
            .collect();
        for w in blanks.windows(2) {
            b.push_quad(w[0], pred, w[1], None).unwrap();
        }
        b.push_quad(blanks[blanks.len() - 1], pred, blanks[0], None)
            .unwrap();
        b.push_quad(blanks[0], bad, blanks[1], None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                try_canonicalize(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "the inadmissibility must be reported, not masked by budget exhaustion"
        );
    }

    /// `check_admissible` is the same predicate the canonicalizer applies, exposed for
    /// screening at write time. If the two could disagree, screening would be theatre.
    #[test]
    fn check_admissible_agrees_with_the_canonicalizer_on_both_answers() {
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        b.push_quad(s, pred, o, None).unwrap();
        let clean = b.freeze().expect("valid");
        assert!(check_admissible(&clean).is_ok());
        assert!(
            try_canonicalize(
                &clean,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .is_ok()
        );

        let mut b = RdfDatasetBuilder::new();
        let (s, o) = (iri(&mut b, "s"), iri(&mut b, "o"));
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(s, bad, o, None).unwrap();
        let dirty = b.freeze().expect("valid");
        let screened = check_admissible(&dirty).expect_err("inadmissible");
        match try_canonicalize(
            &dirty,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => assert_eq!(
                CanonError::ReservedVocabulary(err),
                screened,
                "screening and canonicalization must name the same violation"
            ),
            other => panic!("expected a refusal; got {other:?}"),
        }
    }

    /// Every overlay entry point preserves the original reserved-vocabulary
    /// refusal, including graph-scoped identity production.
    #[test]
    fn public_overlay_entry_points_return_reserved_vocabulary() {
        let mut b = RdfDatasetBuilder::new();
        let (s, o) = (iri(&mut b, "s"), iri(&mut b, "o"));
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        let graph = b.intern_iri("http://example.org/g").unwrap();
        b.push_quad(s, bad, o, None).unwrap();
        b.push_quad(s, bad, o, Some(graph)).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            try_canonicalize(
                &ds,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
        for hash in [CanonHash::Sha256, CanonHash::Sha384] {
            assert!(matches!(
                try_canonicalize_with(
                    &ds,
                    hash,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ));
            assert!(matches!(
                try_canonicalize_view(
                    &*ds,
                    hash,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ));
            assert!(matches!(
                try_canonicalize_graph_view(
                    &*ds,
                    "http://example.org/g",
                    hash,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ));
        }
        assert!(matches!(
            try_graph_digest_view(
                &*ds,
                "http://example.org/g",
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
    }

    /// The overlay's OWN lowering is not input and must not trip the sweep — otherwise
    /// the rule would refuse every dataset carrying a reifier, which is most of the
    /// reason this module exists.
    #[test]
    fn the_overlays_own_sentinels_do_not_trip_the_sweep() {
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_annotation(r, pred, o).unwrap();
        let ds = b.freeze().expect("valid");
        let out = try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("a genuine overlay must canonicalize");
        assert!(out.nquads().contains("<urn:purrdf:rdfc:reifies>"));
        assert!(out.nquads().contains("<urn:purrdf:rdfc:annotation>"));
    }

    // -----------------------------------------------------------------------
    // Idempotence: canonicalization admits its own output and reproduces it
    // -----------------------------------------------------------------------

    /// Which way a fixture spells its RDF 1.2 statement layer.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Spelling {
        /// The reifier and annotation rows pushed into the side tables — the dataset
        /// a producer builds.
        Native,
        /// Each of those rows pushed as the plain quad its canonical line IS — the
        /// dataset a reader of the canonical document builds.
        Lowered,
    }

    /// A fixture carrying reifiers, an annotation and scoped blanks, in either
    /// spelling.
    ///
    /// [`Spelling::Lowered`] STANDS IN FOR PARSING the canonical document back:
    /// `purrdf-core` holds no N-Quads parser (the parsers live above this crate, so
    /// reaching for one here would invert the dependency), and the tests below tie
    /// the stand-in to the actual bytes rather than asserting it on trust — the
    /// lowered form carries no statement layer at all, holds exactly one quad per
    /// canonical line, and its terms are the ones those lines name. That is what a
    /// faithful parse of those bytes produces, up to blank-node labels — and
    /// canonicalization is invariant under those by construction, which
    /// `isomorphic_blank_relabeling_is_byte_equal` pins.
    ///
    /// Both reifier subject shapes the lowering can emit are covered: a blank node
    /// (default graph) and an IRI (named graph).
    fn statement_layer_fixture(spelling: Spelling) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let (p, q, o) = (iri(&mut b, "p"), iri(&mut b, "q"), iri(&mut b, "o"));
        let g = iri(&mut b, "g");
        let shared = b.intern_blank("n", BlankScope::DEFAULT).unwrap();
        let scoped = b.intern_blank("n", BlankScope(4)).unwrap();
        b.push_quad(shared, p, o, None).unwrap();
        b.push_quad(scoped, p, o, Some(g)).unwrap();
        let triple = b.intern_triple(shared, p, o).unwrap();
        let blank_reifier = b.intern_blank("r", BlankScope(7)).unwrap();
        let iri_reifier = iri(&mut b, "nr");
        match spelling {
            Spelling::Native => {
                b.push_reifier_in_graph(blank_reifier, triple, None)
                    .unwrap();
                b.push_reifier_in_graph(iri_reifier, triple, Some(g))
                    .unwrap();
                b.push_annotation_in_graph(blank_reifier, q, o, None)
                    .unwrap();
            }
            Spelling::Lowered => {
                let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
                let annotation = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
                b.push_quad(blank_reifier, reifies, triple, None).unwrap();
                b.push_quad(iri_reifier, reifies, triple, Some(g)).unwrap();
                b.push_quad(blank_reifier, q, o, Some(annotation)).unwrap();
            }
        }
        b.freeze().expect("valid")
    }

    /// `canon(canon(g)) == canon(g)`, bytes and digest alike — the property whose
    /// absence meant the canonicalizer could not read back the document it had just
    /// written, and so could not re-derive an identity it had just minted.
    ///
    /// The second pass runs over the LOWERED spelling, which is the dataset those
    /// bytes parse to; the assertions below it pin that correspondence to the bytes
    /// themselves rather than to the fixture's good intentions.
    #[test]
    fn canonicalization_is_idempotent_over_its_own_output() {
        let native = statement_layer_fixture(Spelling::Native);
        let reread = statement_layer_fixture(Spelling::Lowered);

        let first = try_canonicalize(
            &native,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        assert!(
            first.nquads().contains("<urn:purrdf:rdfc:reifies>")
                & first.nquads().contains("<urn:purrdf:rdfc:annotation>")
                & first.nquads().contains("_:c14n"),
            "the fixture must reach both sentinels and the labeler: {}",
            first.nquads()
        );

        // The stand-in really is the document: no statement layer of its own, and one
        // quad for every canonical line.
        assert_eq!(reread.reifier_quads().count(), 0);
        assert_eq!(reread.annotation_quads().count(), 0);
        assert_eq!(
            reread.quads().count(),
            first.nquads().lines().count(),
            "the re-read dataset must hold exactly the canonical document's rows"
        );

        let second = try_canonicalize(
            &reread,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("the canonical document must be admissible");
        assert_eq!(
            second.nquads(),
            first.nquads(),
            "canonicalizing the canonical document must reproduce it byte for byte"
        );
        assert_eq!(
            ContentDigest::of(second.nquads().as_bytes()),
            ContentDigest::of(first.nquads().as_bytes()),
            "equal bytes must mint equal identity"
        );

        // And a THIRD pass changes nothing either — idempotence, not a one-off.
        assert_eq!(
            try_canonicalize(
                &reread,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            second.nquads()
        );
    }

    /// The same property through the graph-scoped entry point.
    ///
    /// A per-graph canonical document is graph-ERASING, so its rows come back in the
    /// default graph — including the annotation row, whose named-graph form is the one
    /// shape the lowering writes as a five-token line no quad can hold. Re-reading that
    /// document and canonicalizing the whole of it must reproduce the per-graph bytes,
    /// which is what a carrier that pins a per-graph digest re-derives.
    #[test]
    fn graph_scoped_canonicalization_is_idempotent_over_its_own_output() {
        let mut b = RdfDatasetBuilder::new();
        let (p, q, o) = (iri(&mut b, "p"), iri(&mut b, "q"), iri(&mut b, "o"));
        let g = iri(&mut b, "g");
        let member = b.intern_blank("m", BlankScope(2)).unwrap();
        b.push_quad(member, p, o, Some(g)).unwrap();
        let triple = b.intern_triple(member, p, o).unwrap();
        let reifier = iri(&mut b, "r");
        b.push_reifier_in_graph(reifier, triple, Some(g)).unwrap();
        b.push_annotation_in_graph(reifier, q, o, Some(g)).unwrap();
        // A neighbouring default-graph row that the scope must not admit.
        b.push_quad(o, p, o, None).unwrap();
        let native = b.freeze().expect("valid");

        let scoped = try_canonicalize_graph_view(
            &*native,
            "http://example.org/g",
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        assert!(
            scoped.nquads().contains("<urn:purrdf:rdfc:reifies>")
                & scoped.nquads().contains("<urn:purrdf:rdfc:annotation> ."),
            "the per-graph document must carry both lowered rows, graph-erased: {}",
            scoped.nquads()
        );

        // The document, read back: every row in the default graph, the statement
        // layer spelled as the plain quads those lines are.
        let mut b = RdfDatasetBuilder::new();
        let (p, q, o) = (iri(&mut b, "p"), iri(&mut b, "q"), iri(&mut b, "o"));
        let member = b.intern_blank("m", BlankScope::DEFAULT).unwrap();
        let triple = b.intern_triple(member, p, o).unwrap();
        let reifier = iri(&mut b, "r");
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        let annotation = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_quad(member, p, o, None).unwrap();
        b.push_quad(reifier, reifies, triple, None).unwrap();
        b.push_quad(reifier, q, o, Some(annotation)).unwrap();
        let reread = b.freeze().expect("valid");
        assert_eq!(
            reread.quads().count(),
            scoped.nquads().lines().count(),
            "the re-read dataset must hold exactly the per-graph document's rows"
        );

        assert_eq!(
            try_canonicalize(
                &reread,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .expect("a per-graph canonical document must be admissible")
            .nquads(),
            scoped.nquads(),
            "re-canonicalizing a per-graph document must reproduce it byte for byte"
        );
        assert_eq!(
            try_graph_digest_view(
                &*native,
                "http://example.org/g",
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap(),
            ContentDigest::of(
                try_canonicalize(
                    &reread,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                )
                .expect("admissible")
                .nquads()
                .as_bytes()
            ),
            "the per-graph digest must be re-derivable from the document it covers"
        );
    }

    /// The soundness statement of the fold: a genuine statement-layer row and the
    /// plain quad that spells it are the same content, so they canonicalize to the
    /// same bytes — reifiers and annotations alike, and through every entry point.
    #[test]
    fn a_spelled_row_and_the_row_it_spells_canonicalize_identically() {
        let native = statement_layer_fixture(Spelling::Native);
        let spelled = statement_layer_fixture(Spelling::Lowered);

        assert_eq!(
            try_canonicalize(
                &native,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &spelled,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
        assert_eq!(
            try_canonicalize_with(
                &native,
                CanonHash::Sha384,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize_with(
                &spelled,
                CanonHash::Sha384,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            "the fold is in the ingestion seam, so it is hash-algorithm-independent"
        );
        assert_eq!(
            try_canonicalize_view(
                &*native,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize_view(
                &*spelled,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            "the view-generic entry point folds too — one seam, not two"
        );
        assert_eq!(
            blank_count(&native).unwrap(),
            blank_count(&spelled).unwrap(),
            "the blank sweep reads the folded rows, so it agrees across spellings"
        );
        assert!(
            check_admissible(&spelled).is_ok(),
            "screening must admit exactly what canonicalization admits"
        );
        assert!(
            datasets_are_byte_equal(&native, &spelled),
            "the two spellings must be one identity"
        );
    }

    /// Whether two datasets mint the same identity under this profile.
    fn datasets_are_byte_equal(a: &RdfDataset, b: &RdfDataset) -> bool {
        ContentDigest::of(
            try_canonicalize(
                a,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
            )
            .unwrap()
            .nquads()
            .as_bytes(),
        ) == ContentDigest::of(
            try_canonicalize(
                b,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
            )
            .unwrap()
            .nquads()
            .as_bytes(),
        )
    }

    /// The fold is SHAPE-EXACT, and these are its near misses: each differs from an
    /// emitted shape in exactly one respect, and each must still be refused.
    ///
    /// This is the half of the rule that stops forgery, so it is asserted against the
    /// neighbours rather than against a distant counterexample: a fold that were even
    /// slightly wider would admit one of these, and admitting one of these WOULD be a
    /// collision — none of them denotes the row it resembles.
    #[test]
    fn the_fold_is_shape_exact_and_its_near_misses_still_refuse() {
        // The sentinel predicate over an object that is NOT a triple term: it denotes
        // no reifier binding, because a reifier binds a triple term and nothing else.
        let mut b = RdfDatasetBuilder::new();
        let (r, o) = (iri(&mut b, "r"), iri(&mut b, "o"));
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, reifies, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        match try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => {
                assert_eq!(err.iri(), SENTINEL_REIFIES);
                assert_eq!(err.position(), TermPosition::Predicate);
            }
            other => panic!("a non-triple object must still be refused; got {other:?}"),
        }

        // A different name in the reserved namespace as the predicate: the rule is
        // over the namespace, and only the two lowered shapes are folded.
        let mut b = RdfDatasetBuilder::new();
        let (r, p, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        let unminted = b.intern_iri("urn:purrdf:rdfc:reifies-ish").unwrap();
        let triple = b.intern_triple(r, p, o).unwrap();
        b.push_quad(r, unminted, triple, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                try_canonicalize(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "only the sentinel spelling folds, not a neighbour in the namespace"
        );

        // The sentinel in OBJECT position: no lowered row ever puts it there.
        let mut b = RdfDatasetBuilder::new();
        let (r, p) = (iri(&mut b, "r"), iri(&mut b, "p"));
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, p, reifies, None).unwrap();
        let ds = b.freeze().expect("valid");
        match try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => {
                assert_eq!(err.position(), TermPosition::Object);
            }
            other => panic!("the sentinel in object position must refuse; got {other:?}"),
        }

        // The annotation sentinel as a PREDICATE rather than as a lone graph slot.
        let mut b = RdfDatasetBuilder::new();
        let (r, o) = (iri(&mut b, "r"), iri(&mut b, "o"));
        let annotation = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_quad(r, annotation, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                try_canonicalize(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "the annotation sentinel is a graph marker, never a predicate"
        );

        // A folded row may not smuggle a reserved IRI past the sweep in the slots the
        // fold does NOT consume: the triple term is still swept.
        let mut b = RdfDatasetBuilder::new();
        let (r, p) = (iri(&mut b, "r"), iri(&mut b, "p"));
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        let hidden = b.intern_iri("urn:purrdf:rdfc:hidden").unwrap();
        let triple = b.intern_triple(r, p, hidden).unwrap();
        b.push_quad(r, reifies, triple, None).unwrap();
        let ds = b.freeze().expect("valid");
        match try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => {
                assert_eq!(err.iri(), "urn:purrdf:rdfc:hidden");
                assert_eq!(err.position(), TermPosition::Object);
            }
            other => panic!("a reserved IRI inside a folded row must refuse; got {other:?}"),
        }

        // Same for the annotation fold's predicate and object slots.
        let mut b = RdfDatasetBuilder::new();
        let r = iri(&mut b, "r");
        let annotation = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        let hidden = b.intern_iri("urn:purrdf:rdfc:hidden").unwrap();
        b.push_quad(r, hidden, r, Some(annotation)).unwrap();
        let ds = b.freeze().expect("valid");
        match try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(CanonError::ReservedVocabulary(err)) => {
                assert_eq!(err.iri(), "urn:purrdf:rdfc:hidden");
                assert_eq!(err.position(), TermPosition::Predicate);
            }
            other => panic!("a reserved annotation predicate must refuse; got {other:?}"),
        }

        // The neighbouring VALID case, so the refusals above are not passing by
        // refusing everything: the emitted shapes themselves still fold.
        assert!(
            try_canonicalize(
                &statement_layer_fixture(Spelling::Lowered),
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .is_ok(),
            "the exact emitted shapes must remain admissible"
        );
    }

    /// The profile identity a consumer pins is readable from the API, and the reserved
    /// namespace really is the prefix of the sentinels the overlay lowers into — the
    /// one relationship the whole refusal argument rests on.
    #[test]
    fn the_profile_identity_and_the_reserved_namespace_are_consistent() {
        assert_eq!(CANON_PROFILE_ID, "purrdf-rdfc12");
        assert_eq!(CANON_PROFILE_VERSION, 3);
        assert!(SENTINEL_REIFIES.starts_with(RESERVED_NAMESPACE));
        assert!(SENTINEL_ANNOTATION_GRAPH.starts_with(RESERVED_NAMESPACE));
    }

    #[test]
    fn empty_dataset_canonicalizes_to_empty() {
        let ds = RdfDatasetBuilder::new().freeze().expect("valid");
        assert_eq!(canon(&ds).nquads(), "");
    }

    #[test]
    fn literal_forms_are_verbatim() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p) = (iri(&mut b, "s"), iri(&mut b, "p"));
        // A typed literal whose lexical form MUST NOT be normalized (0.70 != 0.7).
        let lit = b
            .intern_literal(RdfLiteral::typed(
                "0.70",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_quad(s, p, lit, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            canon(&ds)
                .nquads()
                .contains("\"0.70\"^^<http://www.w3.org/2001/XMLSchema#decimal>"),
            "lexical form preserved: {}",
            canon(&ds).nquads()
        );
    }

    #[test]
    fn xsd_string_is_bare_and_directional_literal_renders() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, q) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "q"));
        let plain = b.intern_literal(RdfLiteral::simple("hi")).unwrap();
        let rtl = b
            .intern_literal(RdfLiteral {
                lexical_form: "مرحبا".to_owned(),
                datatype: None,
                language: Some("ar".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        b.push_quad(s, p, plain, None).unwrap();
        b.push_quad(s, q, rtl, None).unwrap();
        let out_owner = canon(&ds_of(b));
        let out = out_owner.nquads();
        assert!(out.contains("\"hi\" ."), "xsd:string bare: {out}");
        assert!(
            out.contains("\"مرحبا\"@ar--rtl ."),
            "directional literal: {out}"
        );
    }

    fn ds_of(b: RdfDatasetBuilder) -> Arc<RdfDataset> {
        b.freeze().expect("valid")
    }

    #[test]
    fn isomorphic_blank_relabeling_is_byte_equal() {
        use super::super::term::BlankScope;
        let build = |l: &str, scope: u32| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let p = iri(&mut b, "p");
            let o = iri(&mut b, "o");
            let blank = b.intern_blank(l, BlankScope(scope)).unwrap();
            b.push_quad(blank, p, o, None).unwrap();
            b.freeze().expect("valid")
        };
        let a = build("x", 0);
        let c = build("totally-different", 9);
        assert_eq!(
            canon(&a).nquads(),
            canon(&c).nquads(),
            "blank label/scope must not affect canon"
        );
    }

    /// The symmetric two-blank ring the OLD FNV comparator false-negatived: now it
    /// canonicalizes deterministically and two relabelings are byte-equal.
    #[test]
    fn symmetric_ring_resolves_deterministically() {
        use super::super::term::BlankScope;
        let build = |l1: &str, l2: &str| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let (p, q) = (iri(&mut b, "p"), iri(&mut b, "q"));
            let x = b.intern_blank(l1, BlankScope(0)).unwrap();
            let y = b.intern_blank(l2, BlankScope(0)).unwrap();
            b.push_quad(x, p, y, None).unwrap();
            b.push_quad(y, q, x, None).unwrap();
            b.freeze().expect("valid")
        };
        let a = build("x", "y");
        let c = build("m", "n");
        let ca_owner = canon(&a);
        let ca = ca_owner.nquads();
        assert_eq!(
            ca,
            canon(&c).nquads(),
            "relabeled ring must canonicalize identically"
        );
        assert!(
            ca.contains("_:c14n0") & ca.contains("_:c14n1"),
            "stable labels: {ca}"
        );
    }

    #[test]
    fn self_loop_canonicalizes() {
        use super::super::term::BlankScope;
        let mut b = RdfDatasetBuilder::new();
        let p = iri(&mut b, "p");
        let x = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
        b.push_quad(x, p, x, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert_eq!(
            canon(&ds).nquads(),
            "_:c14n0 <http://example.org/p> _:c14n0 .\n"
        );
    }

    /// Differently-wired blank graphs must NOT be byte-equal.
    #[test]
    fn different_wiring_differs() {
        use super::super::term::BlankScope;
        let build = |neighbour: &str| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let (p, link, s) = (iri(&mut b, "p"), iri(&mut b, "link"), iri(&mut b, "s"));
            let blank = b.intern_blank("b", BlankScope::DEFAULT).unwrap();
            let nb = iri(&mut b, neighbour);
            b.push_quad(s, p, blank, None).unwrap();
            b.push_quad(blank, link, nb, None).unwrap();
            b.freeze().expect("valid")
        };
        assert_ne!(canon(&build("o1")).nquads(), canon(&build("o2")).nquads());
    }

    /// Reifier COUNT is observable in the canonical form (the headline gate).
    #[test]
    fn reifier_count_shows_in_canon() {
        let build = |reifiers: &[&str]| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
            let triple = b.intern_triple(s, p, o).unwrap();
            b.push_quad(s, p, o, None).unwrap();
            for r in reifiers {
                let rid = iri(&mut b, r);
                b.push_reifier(rid, triple).unwrap();
            }
            b.freeze().expect("valid")
        };
        let one_owner = canon(&build(&["r1"]));
        let one = one_owner.nquads();
        let two_owner = canon(&build(&["r1", "r2"]));
        let two = two_owner.nquads();
        assert_ne!(one, two, "two reifiers must differ from one");
        assert!(
            one.contains("<urn:purrdf:rdfc:reifies> <<( "),
            "reifier sentinel: {one}"
        );
        assert!(
            two.contains(
                "<<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>>"
            ),
            "triple term rendered: {two}"
        );
    }

    /// Annotation presence is observable.
    #[test]
    fn annotation_shows_in_canon() {
        let build = |annotated: bool| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
            let triple = b.intern_triple(s, p, o).unwrap();
            let r = iri(&mut b, "r");
            b.push_quad(s, p, o, None).unwrap();
            b.push_reifier(r, triple).unwrap();
            if annotated {
                let (ap, ao) = (iri(&mut b, "ap"), iri(&mut b, "ao"));
                b.push_annotation(r, ap, ao).unwrap();
            }
            b.freeze().expect("valid")
        };
        let with_owner = canon(&build(true));
        let with = with_owner.nquads();
        let without_owner = canon(&build(false));
        let without = without_owner.nquads();
        assert_ne!(with, without);
        assert!(
            with.contains("<urn:purrdf:rdfc:annotation> ."),
            "annotation graph sentinel: {with}"
        );
    }

    #[test]
    fn blank_count_counts_distinct_including_nested() {
        use super::super::term::BlankScope;
        let mut b = RdfDatasetBuilder::new();
        let p = iri(&mut b, "p");
        let x = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
        let y = b.intern_blank("y", BlankScope::DEFAULT).unwrap();
        b.push_quad(x, p, y, None).unwrap();
        b.push_quad(y, p, x, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert_eq!(blank_count(&ds).unwrap(), 2);
    }

    #[test]
    fn fixed_label_paths_order_prefix_labels_by_concatenation() {
        let mut labels = ["b1", "b10", "b2"];
        labels.sort_unstable_by(|left, right| fixed_label_order(left, right));
        assert_eq!(
            format!("_:{}_:{}_:{}", labels[0], labels[1], labels[2]),
            "_:b10_:b1_:b2"
        );
    }

    /// A symmetric ring of twelve blanks suspends more frames than the frame
    /// stack holds inline, so the admitted heap spill is exercised by the
    /// account tests that use that ring; a ring of three does not.
    #[test]
    fn a_twelve_blank_ring_spills_the_frame_stack() {
        let deepest = |n: usize| {
            let mut b = RdfDatasetBuilder::new();
            let p = iri(&mut b, "p");
            let nodes: Vec<_> = (0..n)
                .map(|k| {
                    b.intern_blank(&format!("r{k}"), BlankScope::DEFAULT)
                        .unwrap()
                })
                .collect();
            for (k, &node) in nodes.iter().enumerate() {
                b.push_quad(node, p, nodes[(k + 1) % n], None).unwrap();
            }
            let dataset = b.freeze().unwrap();
            let run = SearchRun::new(RDFC_V2_CORPUS_POLICY, None);
            let mut state = CanonState::new(
                dataset.as_ref(),
                CanonScope::Dataset,
                CanonPresentation::Overlay,
                CanonHash::Sha256,
                &run,
            );
            let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
            let mut memory = Memory::new(&mut storage);
            let footprints = state.collect_incidence(&mut memory).unwrap();
            for &id in &state.blanks {
                let hash = first_degree_of(&state, id, &footprints).unwrap();
                state.first_degree.push(hash);
            }
            let root = state.blanks[0];
            let mut entry = IdIssuer::new(TEMP_PREFIX, true);
            entry.issue(root, &mut memory).unwrap();
            let (_, issuer) = state
                .hash_n_degree(root, entry, &footprints, &mut memory)
                .expect("a symmetric ring completes");
            issuer.release(&mut memory).unwrap();
            state.release_incidence(footprints, &mut memory).unwrap();
            run.deepest.get()
        };
        assert!(deepest(12) > 8, "twelve blanks leave the inline slots");
        assert!(deepest(3) <= 8, "three blanks stay inside them");
    }

    #[test]
    fn permutations_are_lexicographic_identity_first() {
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = Memory::new(&mut resident);
        let charge = Charge::new(true);
        let mut cursor =
            Permutations::new(vec![10u32, 20, 30], false, charge, &mut memory).unwrap();
        let mut perms = Vec::new();
        while cursor.advance() {
            perms.push(cursor.current().collect::<Vec<_>>());
        }
        assert_eq!(perms.len(), 6);
        assert_eq!(perms[0], vec![10, 20, 30], "identity first");
        assert_eq!(perms[5], vec![30, 20, 10], "reverse last");
        let mut singleton = Permutations::new(vec![7u32], false, charge, &mut memory).unwrap();
        assert!(singleton.advance());
        assert!(singleton.current().eq([7]));
        assert!(!singleton.advance());
    }

    /// purrdf-EXT n-degree path: a symmetric blank pair reachable ONLY through
    /// quoted triple-term slots — the `.s`/`.o` position paths in
    /// [`CanonState::related_in_slot`] that the W3C suite never exercises. The
    /// automorphism must resolve deterministically (two relabelings byte-equal),
    /// and an asymmetric sibling must canonicalize differently.
    #[test]
    fn nested_triple_term_symmetry_resolves_deterministically() {
        use super::super::term::BlankScope;
        // <base> <ref> <<( x <link> y )>> .
        // <base> <ref> <<( y <link> x )>> .   — symmetric under x<->y, the symmetry
        // mediated entirely by blanks nested inside triple terms (no top-level blank
        // edge), so resolving it forces the triple-term-recursing n-degree search.
        let build = |l1: &str, l2: &str| -> Arc<RdfDataset> {
            let mut b = RdfDatasetBuilder::new();
            let (base, refp, link) = (iri(&mut b, "base"), iri(&mut b, "ref"), iri(&mut b, "link"));
            let x = b.intern_blank(l1, BlankScope(0)).unwrap();
            let y = b.intern_blank(l2, BlankScope(0)).unwrap();
            let t1 = b.intern_triple(x, link, y).unwrap();
            let t2 = b.intern_triple(y, link, x).unwrap();
            b.push_quad(base, refp, t1, None).unwrap();
            b.push_quad(base, refp, t2, None).unwrap();
            b.freeze().expect("valid")
        };
        let ca_owner = canon(&build("x", "y"));
        let ca = ca_owner.nquads();
        assert_eq!(
            ca,
            canon(&build("m", "n")).nquads(),
            "nested-triple-term automorphism must canonicalize identically regardless of input labels"
        );
        assert!(
            ca.contains("_:c14n0") & ca.contains("_:c14n1"),
            "two stable nested blank labels: {ca}"
        );
        assert!(ca.contains("<<("), "triple terms rendered: {ca}");

        // Break the symmetry: give x one extra ground edge nested in a triple term.
        // x and y are no longer automorphic, so the canon output must differ.
        let asym = {
            let mut b = RdfDatasetBuilder::new();
            let (base, refp, link, tag) = (
                iri(&mut b, "base"),
                iri(&mut b, "ref"),
                iri(&mut b, "link"),
                iri(&mut b, "tag"),
            );
            let x = b.intern_blank("x", BlankScope(0)).unwrap();
            let y = b.intern_blank("y", BlankScope(0)).unwrap();
            let t1 = b.intern_triple(x, link, y).unwrap();
            let t2 = b.intern_triple(y, link, x).unwrap();
            let t3 = b.intern_triple(x, link, tag).unwrap();
            b.push_quad(base, refp, t1, None).unwrap();
            b.push_quad(base, refp, t2, None).unwrap();
            b.push_quad(base, refp, t3, None).unwrap();
            b.freeze().expect("valid")
        };
        assert_ne!(
            ca,
            canon(&asym).nquads(),
            "an asymmetric nested-triple graph must not canonicalize to the symmetric one"
        );
    }

    // -----------------------------------------------------------------------
    // canonical_relabel: the caller-invoked recourse for egress-illegal labels
    // -----------------------------------------------------------------------

    /// The blank `(label, scope)` pairs the dataset's TERM TABLE carries.
    fn output_blanks(ds: &RdfDataset) -> BTreeSet<(String, BlankScope)> {
        (0..ds.term_count())
            .filter_map(|i| {
                match ds.resolve(
                    TermId::from_index(i as u32).expect("stored term index is representable"),
                ) {
                    TermRef::Blank { label, scope } => Some((label.to_owned(), scope)),
                    _ => None,
                }
            })
            .collect()
    }

    /// A dataset whose blanks carry labels illegal in every constrained egress
    /// alphabet, across every blank surface (quads, graph name, quoted triple,
    /// reifier, annotation) and across scopes.
    fn hostile_blank_dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = iri(&mut b, "p");
        let o = iri(&mut b, "o");
        let bad = b.intern_blank("bad label", BlankScope::DEFAULT).unwrap();
        let ctl = b.intern_blank("ctl\u{1}byte", BlankScope::DEFAULT).unwrap();
        let uni = b.intern_blank("日本 空白", BlankScope(3)).unwrap();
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
        b.freeze().expect("valid")
    }

    #[test]
    fn canonical_relabel_output_labels_are_exactly_the_c14n_set() {
        use crate::blank_label::{LabelAlphabet, escape_label, is_valid_label};
        let ds = hostile_blank_dataset();
        let canonical = try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        let out = canonical_relabel(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("relabel");
        let expected: BTreeSet<(String, BlankScope)> = canonical
            .labels()
            .map(|(_, label)| (label.to_string(), BlankScope::DEFAULT))
            .collect();
        let got = output_blanks(&out);
        assert_eq!(got, expected, "output blanks must be exactly the c14n set");
        for (label, scope) in &got {
            assert_eq!(*scope, BlankScope::DEFAULT);
            // Legal under EVERY constrained egress alphabet (the serializer
            // gates for Turtle-family BLANK_NODE_LABEL and RDF/XML NCName).
            for alphabet in [
                LabelAlphabet::BlankNodeLabel,
                LabelAlphabet::NcName,
                LabelAlphabet::XmlText,
            ] {
                assert!(
                    is_valid_label(label, alphabet),
                    "{label:?} must be legal under {alphabet:?}"
                );
                // …so the egress escape is the IDENTITY on a canonical label:
                // relabeling before egress is the way to a byte-stable
                // re-serialization.
                assert_eq!(
                    escape_label(label, alphabet),
                    label.as_str(),
                    "the escape must not touch a canonical label under {alphabet:?}"
                );
            }
        }
    }

    #[test]
    fn canonical_relabel_is_idempotent_and_isomorphism_preserving() {
        let ds = hostile_blank_dataset();
        let once = canonical_relabel(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("relabel once");
        let twice = canonical_relabel(
            &once,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("relabel twice");
        assert_eq!(
            try_canonicalize(
                &once,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &ds,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            "relabeling must preserve the isomorphism class"
        );
        assert_eq!(
            try_canonicalize(
                &twice,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize(
                &once,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            "relabeling a relabeled dataset must change nothing (canonical bytes)"
        );
        assert_eq!(
            output_blanks(&twice),
            output_blanks(&once),
            "relabel twice = once, label for label"
        );
    }

    #[test]
    fn canonical_relabel_covers_a_declaration_only_blank_graph() {
        use crate::blank_label::{LabelAlphabet, is_valid_label};
        let mut b = RdfDatasetBuilder::new();
        let (p, o) = (iri(&mut b, "p"), iri(&mut b, "o"));
        let seen = b.intern_blank("seen blank", BlankScope::DEFAULT).unwrap();
        b.push_quad(seen, p, o, None).unwrap();
        // These empty graphs are invisible to the RDFC search. They continue
        // its numbering by source label and scope, not insertion order.
        let declarations = [
            ("z", 4, "c14n4"),
            ("a", 9, "c14n2"),
            ("b", 0, "c14n3"),
            ("a", 2, "c14n1"),
        ]
        .map(|(label, scope, expected)| {
            let graph = b.intern_blank(label, BlankScope(scope)).unwrap();
            b.declare_named_graph(graph).unwrap();
            (graph, expected)
        });
        let ds = b.freeze().expect("valid");
        let relabeled = canonical_relabel_with_mapping(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("relabel");
        let out = relabeled.dataset();
        let got = output_blanks(out);
        assert_eq!(got.len(), 5, "all blanks survive: {got:?}");
        for (label, scope) in &got {
            assert_eq!(*scope, BlankScope::DEFAULT);
            assert!(label.starts_with(CANON_PREFIX), "{label:?}");
            assert!(is_valid_label(label, LabelAlphabet::BlankNodeLabel));
            assert!(is_valid_label(label, LabelAlphabet::NcName));
        }
        assert_eq!(out.named_graphs().count(), declarations.len());
        for (source, expected) in declarations {
            let graph = relabeled.map_term(source).unwrap();
            assert!(out.has_named_graph(graph));
            assert_eq!(
                out.resolve(graph),
                TermRef::Blank {
                    label: expected,
                    scope: BlankScope::DEFAULT
                }
            );
        }
        let unmapped = canonical_relabel(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("relabel without a mapping");
        assert_eq!(output_blanks(&unmapped), got);
        assert_eq!(
            crate::ContentIdentified::content_identity(&unmapped).unwrap(),
            crate::ContentIdentified::content_identity(out).unwrap()
        );
    }

    // -----------------------------------------------------------------------
    // The view seam: the flat entry points ARE the core, at `D = RdfDataset`
    // -----------------------------------------------------------------------

    /// A dataset exercising every surface the seam had to carry over: blanks in
    /// two scopes, a quoted triple term, reifier and annotation rows in both the
    /// default graph and a named one, and a declaration-only named graph.
    fn seam_dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let (p, q, o) = (iri(&mut b, "p"), iri(&mut b, "q"), iri(&mut b, "o"));
        let g = iri(&mut b, "g");
        let shared = b.intern_blank("n", BlankScope::DEFAULT).unwrap();
        let scoped = b.intern_blank("n", BlankScope(4)).unwrap();
        b.push_quad(shared, p, o, None).unwrap();
        b.push_quad(shared, q, o, None).unwrap();
        b.push_quad(scoped, p, o, Some(g)).unwrap();
        let triple = b.intern_triple(shared, p, o).unwrap();
        b.push_quad(scoped, q, triple, Some(g)).unwrap();
        let reifier = b.intern_blank("r", BlankScope(7)).unwrap();
        b.push_reifier_in_graph(reifier, triple, Some(g)).unwrap();
        b.push_annotation_in_graph(reifier, q, o, Some(g)).unwrap();
        let default_reifier = iri(&mut b, "dr");
        b.push_reifier_in_graph(default_reifier, triple, None)
            .unwrap();
        b.push_annotation_in_graph(default_reifier, q, o, None)
            .unwrap();
        let declared_only = b.intern_blank("declared only", BlankScope(9)).unwrap();
        b.declare_named_graph(declared_only).unwrap();
        b.freeze().expect("valid")
    }

    /// The `&RdfDataset` entry points are wrappers, not a second implementation:
    /// the bytes and the issued labels must be the view core's, identically. If
    /// they could differ, every consumer pinning the flat output would be pinning
    /// something the view path does not reproduce.
    #[test]
    fn the_flat_entry_points_are_the_view_core_at_rdfdataset() {
        let ds = seam_dataset();
        let flat = try_canonicalize_with(
            &ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        let view = try_canonicalize_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        assert_eq!(flat.nquads(), view.nquads());
        assert!(flat.labels().eq(view.labels()));
        assert!(
            flat.nquads().contains("<urn:purrdf:rdfc:reifies>")
                & flat.nquads().contains("<urn:purrdf:rdfc:annotation>")
                & flat.nquads().contains("_:c14n"),
            "the fixture must reach the overlay and the labeler: {}",
            flat.nquads()
        );
        // The defaulted type parameter: `Canonicalized` still names the `TermId`
        // instantiation, so existing call sites keep their key type unchanged.
        let flat: Canonicalized = flat;
        let _: Canonicalized<TermId> = flat;
        // SHA-384 travels the same seam.
        assert_eq!(
            try_canonicalize_with(
                &ds,
                CanonHash::Sha384,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            try_canonicalize_view(
                &*ds,
                CanonHash::Sha384,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
        // And so do the screening surfaces.
        assert_eq!(blank_count(&ds).unwrap(), blank_count_view(&*ds).unwrap());
        assert!(check_admissible(&ds).is_ok() && check_admissible_view(&*ds).is_ok());
    }

    /// The per-graph canonicalization is the named-graph PROJECTION's canonical
    /// form, reached without building the projection. Both halves matter: the
    /// bytes must match for a graph that exists, and a graph that does not exist
    /// must canonicalize to the empty document rather than to anything else —
    /// the flat projection route already answers that way.
    #[test]
    fn graph_scoped_canonicalization_matches_the_named_graph_projection() {
        let ds = seam_dataset();
        let graph = "http://example.org/g";
        let projected_owner = try_canonicalize(
            &ds.project_graph(Some(&crate::RdfTerm::iri(graph))).unwrap(),
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        let projected = projected_owner.nquads();
        assert!(!projected.is_empty(), "the graph must hold content");
        let mut graph_control = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
        assert_eq!(
            try_canonicalize_graph_view(&*ds, graph, CanonHash::Sha256, &mut graph_control)
                .unwrap()
                .nquads(),
            projected
        );
        assert_eq!(
            graph_control.receipts()[0].configuration,
            SearchConfiguration::Rdfc {
                profile_version: CANON_PROFILE_VERSION,
                hash: CanonHash::Sha256,
                presentation: CanonPresentation::Overlay,
                selection: CanonSelection::NamedGraph(graph.to_owned()),
                output: CanonOutput::Document,
            }
        );
        assert_eq!(
            try_graph_digest_view(
                &*ds,
                graph,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap(),
            ContentDigest::of(projected.as_bytes())
        );
        // The default graph's reifier over the same triple term belongs to the
        // default graph alone, so it never reaches `<g>`'s projection.
        assert!(
            !projected.contains("<http://example.org/dr>"),
            "{projected}"
        );
        // A graph the dataset never names selects nothing, exactly as projecting
        // it flat does.
        let absent = "http://example.org/no-such-graph";
        assert_eq!(
            try_canonicalize(
                &ds.project_graph(Some(&crate::RdfTerm::iri(absent)))
                    .unwrap(),
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            ""
        );
        let absent_text = absent.to_owned();
        let canonical =
            labelled::try_canonicalize_graph_view(&*ds, &absent_text, &mut graph_control).unwrap();
        drop(absent_text);
        assert_eq!(canonical.nquads(), "");
        assert_eq!(
            graph_control.receipts()[1].configuration,
            SearchConfiguration::Labelling {
                version: crate::canonical_labelling::VERSION,
                selection: CanonSelection::NamedGraph(absent.to_owned()),
                output: CanonOutput::Document,
            }
        );
        assert_eq!(
            try_canonicalize_graph_view(
                &*ds,
                absent,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads(),
            ""
        );
    }

    /// A reserved IRI in ONE graph refuses that graph and leaves its neighbour
    /// admissible. The second half is the point: a per-graph digest that refused
    /// on another graph's content would not be a function of its own graph, and a
    /// refusal that spread would be the over-refusal mirror of a silent drop.
    #[test]
    fn a_graph_scoped_refusal_does_not_spread_to_a_neighbouring_graph() {
        let mut b = RdfDatasetBuilder::new();
        let (p, o) = (iri(&mut b, "p"), iri(&mut b, "o"));
        let (dirty, clean) = (iri(&mut b, "dirty"), iri(&mut b, "clean"));
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(o, bad, o, Some(dirty)).unwrap();
        b.push_quad(o, p, o, Some(clean)).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            try_canonicalize_graph_view(
                &*ds,
                "http://example.org/dirty",
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
        let neighbour = try_canonicalize_graph_view(
            &*ds,
            "http://example.org/clean",
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("a clean graph must still canonicalize");
        assert_eq!(
            neighbour.nquads(),
            try_canonicalize(
                &ds.project_graph(Some(&crate::RdfTerm::iri("http://example.org/clean")))
                    .unwrap(),
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
            .nquads()
        );
        // The whole dataset IS refused, because the offending row is in it.
        assert!(matches!(
            try_canonicalize_view(
                &*ds,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
    }

    #[test]
    fn canonical_relabel_propagates_canonicalization_refusals() {
        let mut b = RdfDatasetBuilder::new();
        let (s, o) = (iri(&mut b, "s"), iri(&mut b, "o"));
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(s, bad, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(
            matches!(
                canonical_relabel(
                    &ds,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
                ),
                Err(CanonError::ReservedVocabulary(_))
            ),
            "the relabel recourse must refuse exactly what canonicalization refuses"
        );
    }

    // -----------------------------------------------------------------------
    // The presentation axis: `Overlay` is byte-frozen, `FlatAssertion` lowers
    // the statement layer to ordinary quads and deduplicates against the base
    // quad set at the id level.
    // -----------------------------------------------------------------------

    /// Build the shared presentation-axis fixture: one reifier (a blank subject),
    /// one default-graph annotation on it, and one wholly ordinary quad — enough to
    /// exercise both statement-layer row kinds plus a genuine base quad in the same
    /// run.
    fn presentation_fixture() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let reifier = b.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier(reifier, triple).unwrap();
        let conf = iri(&mut b, "confidence");
        let score = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_annotation(reifier, conf, score).unwrap();
        let (os, op, oo) = (iri(&mut b, "os"), iri(&mut b, "op"), iri(&mut b, "oo"));
        b.push_quad(os, op, oo, None).unwrap();
        b.freeze().expect("valid")
    }

    /// Threading the presentation axis through `collect_components` must not move a
    /// single byte of the OVERLAY path's output. The whole existing suite re-running
    /// unchanged (`cargo test -p purrdf-core`) is the same guarantee at crate scale;
    /// this test pins one concrete statement-bearing fixture (a reifier plus an
    /// annotation) against the literal bytes canonicalization produced before the
    /// presentation axis existed, so a future change to this module has one
    /// self-contained diff to check.
    #[test]
    fn the_overlay_presentation_is_byte_identical_to_its_pre_axis_output() {
        let ds = presentation_fixture();
        let canonicalized = try_canonicalize(
            &ds,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .unwrap();
        assert_eq!(
            canonicalized.nquads(),
            "<http://example.org/os> <http://example.org/op> <http://example.org/oo> .\n\
             _:c14n0 <http://example.org/confidence> \"0.9\"^^<http://www.w3.org/2001/XMLSchema#decimal> <urn:purrdf:rdfc:annotation> .\n\
             _:c14n0 <urn:purrdf:rdfc:reifies> <<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>> .\n"
        );
        assert_eq!(
            canonicalized.presentation(),
            Some(CanonPresentation::Overlay),
            "an overlay-producing entry point must report the Overlay presentation on its result"
        );
    }

    /// `FlatAssertion` lowers the reifier and annotation rows to ORDINARY quad lines
    /// carrying their real predicate ids — no sentinel spelling, and the genuine base
    /// quad this fixture also carries stays exactly as it was. Reached only through a
    /// crate-internal call: no public entry point in this module offers this
    /// presentation.
    #[test]
    fn the_flat_presentation_lowers_the_statement_layer_to_ordinary_quads() {
        let ds = presentation_fixture();
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let flat = CanonState::new(
            &ds,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        )
        .run_fallible()
        .unwrap();
        assert_eq!(
            flat.nquads(),
            "<http://example.org/os> <http://example.org/op> <http://example.org/oo> .\n\
             _:c14n0 <http://example.org/confidence> \"0.9\"^^<http://www.w3.org/2001/XMLSchema#decimal> .\n\
             _:c14n0 <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>> .\n"
        );
        assert!(
            !flat.nquads().contains(RESERVED_NAMESPACE),
            "no reserved-namespace IRI may appear in the flat presentation's output: {}",
            flat.nquads()
        );
        assert_eq!(
            flat.presentation(),
            Some(CanonPresentation::FlatAssertion),
            "a flat-producing entry point must report the FlatAssertion presentation on its result"
        );
    }

    /// The flat dedup law: a side-table row whose `(s, p, o, g)` already exists as a
    /// genuine base quad is emitted exactly once — checked AT THE ID LEVEL (a raw
    /// [`collect_components`] walk, not the rendered-text `BTreeSet` `serialize_canonical`
    /// also deduplicates through) so a would-be duplicate component never reaches
    /// the search's component table. Exercised in both the default graph and a named
    /// graph, matching the two graph slots [`collect_components`]'s two `CanonScope`
    /// arms handle separately.
    #[test]
    fn the_flat_dedup_law_emits_a_doubly_spelled_row_exactly_once() {
        /// The real `rdf:reifies` predicate IRI, interned fresh — used here to spell
        /// the same reifier row a second way (real predicate, not sentinel) so the
        /// test can assert the dedup law folds both spellings into one component.
        fn reifies_iri(b: &mut RdfDatasetBuilder) -> TermId {
            b.intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies")
                .unwrap()
        }
        /// How many distinct components the flat presentation emits for `ds` — a raw
        /// [`collect_components`] walk at the id level, counting every callback
        /// invocation rather than rendering and deduplicating text.
        fn component_count(ds: &RdfDataset) -> usize {
            let mut n = 0;
            collect_components::<_, Infallible>(
                ds,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                None,
                &mut |_| {
                    n += 1;
                    Ok(())
                },
            )
            .unwrap();
            n
        }

        // Default graph: the row spelled once (a reifier declaration alone) vs. the
        // same row spelled twice (the declaration AND the literal quad it denotes)
        // must yield the SAME component count and the SAME canonical bytes.
        let mut once = RdfDatasetBuilder::new();
        let (s, pred, o) = (
            iri(&mut once, "s"),
            iri(&mut once, "p"),
            iri(&mut once, "o"),
        );
        let r = once.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = once.intern_triple(s, pred, o).unwrap();
        once.push_reifier(r, triple).unwrap();
        let once = once.freeze().expect("valid");

        let mut twice = RdfDatasetBuilder::new();
        let (s, pred, o) = (
            iri(&mut twice, "s"),
            iri(&mut twice, "p"),
            iri(&mut twice, "o"),
        );
        let r = twice.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = twice.intern_triple(s, pred, o).unwrap();
        twice.push_reifier(r, triple).unwrap();
        let reifies = reifies_iri(&mut twice);
        twice.push_quad(r, reifies, triple, None).unwrap();
        let twice = twice.freeze().expect("valid");

        assert_eq!(
            component_count(&twice),
            component_count(&once),
            "a row spelled twice must contribute exactly the components a row spelled \
             once contributes — no duplicate may reach the component table"
        );
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let flat_once = CanonState::new(
            &once,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        )
        .run_fallible()
        .unwrap();
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let flat_twice = CanonState::new(
            &twice,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        )
        .run_fallible()
        .unwrap();
        assert_eq!(
            flat_twice.nquads(),
            flat_once.nquads(),
            "spelling one default-graph row twice must not change the flat canonical form"
        );

        // Named graph: the same pair, with the row (and its duplicate) declared in a
        // named graph instead of the default graph.
        let mut once_g = RdfDatasetBuilder::new();
        let (s, pred, o) = (
            iri(&mut once_g, "s"),
            iri(&mut once_g, "p"),
            iri(&mut once_g, "o"),
        );
        let r = once_g.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = once_g.intern_triple(s, pred, o).unwrap();
        let g = iri(&mut once_g, "g");
        once_g.push_reifier_in_graph(r, triple, Some(g)).unwrap();
        let once_g = once_g.freeze().expect("valid");

        let mut twice_g = RdfDatasetBuilder::new();
        let (s, pred, o) = (
            iri(&mut twice_g, "s"),
            iri(&mut twice_g, "p"),
            iri(&mut twice_g, "o"),
        );
        let r = twice_g.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = twice_g.intern_triple(s, pred, o).unwrap();
        let g = iri(&mut twice_g, "g");
        twice_g.push_reifier_in_graph(r, triple, Some(g)).unwrap();
        let reifies = reifies_iri(&mut twice_g);
        twice_g.push_quad(r, reifies, triple, Some(g)).unwrap();
        let twice_g = twice_g.freeze().expect("valid");

        assert_eq!(
            component_count(&twice_g),
            component_count(&once_g),
            "the same dedup law must hold when the doubly-spelled row is in a named graph"
        );
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let flat_once_g = CanonState::new(
            &once_g,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        )
        .run_fallible()
        .unwrap();
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let flat_twice_g = CanonState::new(
            &twice_g,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        )
        .run_fallible()
        .unwrap();
        assert_eq!(
            flat_twice_g.nquads(),
            flat_once_g.nquads(),
            "spelling one named-graph row twice must not change the flat canonical form"
        );
    }

    // -----------------------------------------------------------------------
    // The flat presentation must not leak the overlay's reserved sentinel for a
    // base quad that merely SPELLS a statement-layer row, and the two spellings of
    // one row must co-canonicalize under FlatAssertion exactly as they already did
    // under Overlay.
    // -----------------------------------------------------------------------

    /// The flat canonical bytes of `ds`, panicking on refusal (test convenience,
    /// mirroring [`canon`] for the flat presentation).
    fn flat_canon(ds: &RdfDataset) -> Canonicalized {
        try_canonicalize_flat_view(
            ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible")
    }

    /// The flat counterpart of
    /// [`a_literally_asserted_sentinel_row_folds_into_the_reifier_it_denotes`]: a base
    /// quad spelling a reifier row via [`SENTINEL_REIFIES`] must lower to the SAME
    /// `rdf:reifies` row the native reifier lowers to — never to a row still carrying
    /// the sentinel. This is the exact shape of the CLI bug this fix closes: `ex:r
    /// <urn:purrdf:rdfc:reifies> <<( ex:s ex:p ex:o )>>` flat-canonicalizing WITH the
    /// sentinel while the native reifier emits `rdf:reifies` — two identities for one
    /// row.
    #[test]
    fn a_literally_asserted_sentinel_row_folds_into_the_flat_reifier_row_it_denotes() {
        // A: a genuine (native) reifier.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier(r, triple).unwrap();
        let genuine = b.freeze().expect("valid");
        let lowered_owner = flat_canon(&genuine);
        let lowered = lowered_owner.nquads();
        assert!(
            lowered.contains(RDF_REIFIES),
            "the fixture must actually exercise the real-predicate lowering: {lowered}"
        );
        assert!(
            !lowered.contains(RESERVED_NAMESPACE),
            "the native reifier's flat form must never carry the sentinel: {lowered}"
        );

        // B: no native reifier — the sentinel-SPELLED row asserted literally as an
        // ordinary base quad (exactly the adversary's CLI demonstration).
        let mut b = RdfDatasetBuilder::new();
        let (s, o, r) = (iri(&mut b, "s"), iri(&mut b, "o"), iri(&mut b, "r"));
        let pred = iri(&mut b, "p");
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let spelled = b.freeze().expect("valid");
        assert_eq!(
            spelled.reifier_quads().count(),
            0,
            "B must carry no statement layer of its own — the quad IS the input"
        );

        let folded_owner = flat_canon(&spelled);
        let folded = folded_owner.nquads();
        assert_eq!(
            folded, lowered,
            "the sentinel-spelled row and the native reifier it denotes must produce \
             the SAME flat bytes — the sentinel must not leak, and the two \
             spellings must not split identity"
        );
        assert!(
            !folded.contains(RESERVED_NAMESPACE),
            "the spelled row's flat form must never carry the sentinel either: {folded}"
        );

        // C: the row spelled BOTH ways (native + sentinel-spelled base quad) is still
        // exactly one row.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let both = b.freeze().expect("valid");
        assert_eq!(
            flat_canon(&both).nquads(),
            lowered,
            "spelling one row twice (native + sentinel-spelled) must not change the \
             flat canonical form"
        );
    }

    /// The annotation-side twin of
    /// [`a_literally_asserted_sentinel_row_folds_into_the_flat_reifier_row_it_denotes`]:
    /// a base quad spelling an annotation row via [`SENTINEL_ANNOTATION_GRAPH`] (the
    /// sentinel used as the quad's GRAPH) must lower to the SAME `(r, p, o)` row the
    /// native annotation lowers to, with no graph token at all — never to a row still
    /// carrying the annotation sentinel as a fourth token.
    #[test]
    fn a_literally_asserted_sentinel_row_folds_into_the_flat_annotation_row_it_denotes() {
        // A: a genuine (native) annotation.
        let mut b = RdfDatasetBuilder::new();
        let (r, pred, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        b.push_annotation(r, pred, o).unwrap();
        let genuine = b.freeze().expect("valid");
        let lowered_owner = flat_canon(&genuine);
        let lowered = lowered_owner.nquads();
        assert_eq!(
            lowered, "<http://example.org/r> <http://example.org/p> <http://example.org/o> .\n",
            "the fixture must actually exercise the annotation lowering"
        );
        assert!(!lowered.contains(RESERVED_NAMESPACE));

        // B: no native annotation — the sentinel-SPELLED row asserted literally (the
        // sentinel as the quad's graph name, exactly as the adversary's CLI
        // demonstration spells it).
        let mut b = RdfDatasetBuilder::new();
        let (r, pred, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        let sentinel = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_quad(r, pred, o, Some(sentinel)).unwrap();
        let spelled = b.freeze().expect("valid");
        assert_eq!(
            spelled.annotation_quads().count(),
            0,
            "B must carry no statement layer of its own — the quad IS the input"
        );

        let folded_owner = flat_canon(&spelled);
        let folded = folded_owner.nquads();
        assert_eq!(
            folded, lowered,
            "the sentinel-spelled row and the native annotation it denotes must \
             produce the SAME flat bytes — the annotation-graph sentinel must not \
             leak into flat output as a graph name"
        );
        assert!(!folded.contains(RESERVED_NAMESPACE));

        // C: both ways at once.
        let mut b = RdfDatasetBuilder::new();
        let (r, pred, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        let sentinel = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_annotation(r, pred, o).unwrap();
        b.push_quad(r, pred, o, Some(sentinel)).unwrap();
        let both = b.freeze().expect("valid");
        assert_eq!(
            flat_canon(&both).nquads(),
            lowered,
            "spelling one annotation row twice must not change the flat canonical form"
        );
    }

    /// The byte-identity the fold's soundness rests on: a [`Slot::Term`] resolving to
    /// the real `rdf:reifies` IRI and a [`Slot::Sentinel`] literal carrying the exact
    /// same IRI text render to IDENTICAL bytes. This is what makes
    /// [`Component::FlatReifier`] (predicate always rendered as literal text, because
    /// a view holding only a sentinel-spelled quad may never have interned
    /// `rdf:reifies`) a safe stand-in for a natively-lowered [`Component::Quad`]
    /// (predicate rendered from an interned id) regardless of which one the view
    /// happens to intern.
    #[test]
    fn a_flat_reifier_slot_renders_identically_whether_interned_or_literal() {
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        // Intern the real predicate too, so the `Slot::Term` rendering has a genuine
        // id to resolve — proving the comparison, not merely a vacuous one where the
        // id path was never exercised.
        let real_reifies = b.intern_iri(RDF_REIFIES).unwrap();
        let ds = b.freeze().expect("valid");

        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let state = CanonState::new(
            &*ds,
            CanonScope::Dataset,
            CanonPresentation::FlatAssertion,
            CanonHash::Sha256,
            &run,
        );
        let render = BlankRender::Canonical {
            issuer: &state.canonical,
        };

        let mut via_id = String::new();
        state
            .write_component(
                Component::Quad {
                    s: r,
                    p: real_reifies,
                    o: triple,
                    g: None,
                },
                render,
                &mut via_id,
                &mut Memory::new(&mut purrdf_lex::allocation::Resident),
            )
            .unwrap();

        let mut via_literal = String::new();
        state
            .write_component(
                Component::FlatReifier {
                    r,
                    t: triple,
                    g: None,
                },
                render,
                &mut via_literal,
                &mut Memory::new(&mut purrdf_lex::allocation::Resident),
            )
            .unwrap();

        assert_eq!(
            via_id, via_literal,
            "a Slot::Term resolving to the real rdf:reifies IRI and a Slot::Sentinel \
             literal carrying the same IRI text must render byte-identically"
        );
    }

    /// The dedup law's combination `already_native` cannot see by itself: no native
    /// side-table row at all, only TWO base quads spelling the same row two different
    /// ways — the overlay sentinel spelling, and the row's own real predicate/graph.
    /// [`lower_folded_row`] is what closes this combination for the flat presentation.
    #[test]
    fn the_flat_dedup_law_covers_sentinel_and_real_predicate_base_quads_without_a_native_row() {
        // Reifier.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let real = b.intern_iri(RDF_REIFIES).unwrap();
        b.push_quad(r, real, triple, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert_eq!(
            ds.reifier_quads().count(),
            0,
            "no native row in this fixture"
        );

        let bytes_owner = flat_canon(&ds);
        let bytes = bytes_owner.nquads();
        let line_count = bytes.lines().filter(|l| !l.is_empty()).count();
        assert_eq!(
            line_count, 1,
            "a row spelled ONLY as a sentinel-spelled quad and a real-predicate quad \
             (no native side-table row) must still be exactly one flat row: {bytes}"
        );
        assert!(bytes.contains(RDF_REIFIES));
        assert!(!bytes.contains(RESERVED_NAMESPACE));

        // Annotation.
        let mut b = RdfDatasetBuilder::new();
        let (r, pred, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        let sentinel = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_quad(r, pred, o, Some(sentinel)).unwrap();
        b.push_quad(r, pred, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert_eq!(
            ds.annotation_quads().count(),
            0,
            "no native row in this fixture"
        );

        let bytes_owner = flat_canon(&ds);
        let bytes = bytes_owner.nquads();
        let line_count = bytes.lines().filter(|l| !l.is_empty()).count();
        assert_eq!(
            line_count, 1,
            "the annotation twin of the same law: {bytes}"
        );
        assert!(!bytes.contains(RESERVED_NAMESPACE));
    }

    /// The same dedup law, holding when both base-quad spellings live in a NAMED
    /// graph rather than the default graph — the case that exercises
    /// [`base_quad_component`]'s `graph_probe`/erased-`g` split under
    /// [`CanonScope::Graph`]: a probe that (incorrectly) fell back to the default
    /// graph after erasure would fail to find the real-predicate quad and emit two
    /// lines instead of one.
    #[test]
    fn the_flat_dedup_law_holds_for_sentinel_and_real_predicate_base_quads_in_a_named_graph() {
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        let g = iri(&mut b, "g");
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, sentinel, triple, Some(g)).unwrap();
        let real = b.intern_iri(RDF_REIFIES).unwrap();
        b.push_quad(r, real, triple, Some(g)).unwrap();
        let ds = b.freeze().expect("valid");

        let scoped = try_canonicalize_flat_graph_view(
            &*ds,
            "http://example.org/g",
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible");
        let line_count = scoped.nquads().lines().filter(|l| !l.is_empty()).count();
        assert_eq!(
            line_count,
            1,
            "the same dedup law must hold when both spellings live in a named graph: {}",
            scoped.nquads()
        );
        assert!(scoped.nquads().contains(RDF_REIFIES));
        assert!(!scoped.nquads().contains(RESERVED_NAMESPACE));
        // Graph-erasing emission: the per-graph document carries no graph token.
        assert_eq!(
            scoped.nquads(),
            format!(
                "<http://example.org/r> <{RDF_REIFIES}> <<( <http://example.org/s> \
                 <http://example.org/p> <http://example.org/o> )>> .\n"
            )
        );
    }

    /// All three spellings at once (native side-table row + sentinel-spelled base
    /// quad + real-predicate base quad) must still yield exactly one row — the full
    /// combination the fix's dedup laws jointly cover: `already_native` drops the
    /// sentinel-spelled quad (a native row exists), and the native row's own
    /// pre-existing `already_asserted` check drops IT in turn (a real-predicate quad
    /// already asserts it), leaving the real-predicate quad as the row's sole
    /// emitter.
    #[test]
    fn the_flat_dedup_law_covers_all_three_spellings_combined() {
        // Reifier.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier(r, triple).unwrap();
        let sentinel = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, sentinel, triple, None).unwrap();
        let real = b.intern_iri(RDF_REIFIES).unwrap();
        b.push_quad(r, real, triple, None).unwrap();
        let all_three = b.freeze().expect("valid");

        let mut solo = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut solo, "s"),
            iri(&mut solo, "p"),
            iri(&mut solo, "o"),
            iri(&mut solo, "r"),
        );
        let triple = solo.intern_triple(s, pred, o).unwrap();
        solo.push_reifier(r, triple).unwrap();
        let solo = solo.freeze().expect("valid");

        assert_eq!(
            flat_canon(&all_three).nquads(),
            flat_canon(&solo).nquads(),
            "native + sentinel-spelled + real-predicate must still yield exactly one row"
        );

        /// How many distinct components the flat presentation emits for `ds` — the
        /// same raw, id-level [`collect_components`] count used by the sibling test
        /// above, reproduced locally because this test's scope is a separate `#[test]`
        /// function.
        fn component_count(ds: &RdfDataset) -> usize {
            let mut n = 0;
            collect_components::<_, Infallible>(
                ds,
                CanonScope::Dataset,
                CanonPresentation::FlatAssertion,
                None,
                &mut |_| {
                    n += 1;
                    Ok(())
                },
            )
            .unwrap();
            n
        }
        assert_eq!(
            component_count(&all_three),
            component_count(&solo),
            "the three spellings must contribute exactly the components the lone \
             native row contributes"
        );

        // Annotation.
        let mut b = RdfDatasetBuilder::new();
        let (r, pred, o) = (iri(&mut b, "r"), iri(&mut b, "p"), iri(&mut b, "o"));
        b.push_annotation(r, pred, o).unwrap();
        let sentinel = b.intern_iri(SENTINEL_ANNOTATION_GRAPH).unwrap();
        b.push_quad(r, pred, o, Some(sentinel)).unwrap();
        b.push_quad(r, pred, o, None).unwrap();
        let all_three_ann = b.freeze().expect("valid");

        let mut solo_ann = RdfDatasetBuilder::new();
        let (r, pred, o) = (
            iri(&mut solo_ann, "r"),
            iri(&mut solo_ann, "p"),
            iri(&mut solo_ann, "o"),
        );
        solo_ann.push_annotation(r, pred, o).unwrap();
        let solo_ann = solo_ann.freeze().expect("valid");

        assert_eq!(
            flat_canon(&all_three_ann).nquads(),
            flat_canon(&solo_ann).nquads(),
            "annotation: native + sentinel-spelled + real-quad must still yield \
             exactly one row"
        );
        assert_eq!(component_count(&all_three_ann), component_count(&solo_ann));
    }

    /// Admission does not depend on presentation (module contract): the exact same
    /// near misses the overlay refuses are refused, typed, under flat too — paired
    /// with the neighbouring VALID shape (the exact folded shape) staying admitted,
    /// per the over-refusal rule.
    #[test]
    fn flat_presentation_refuses_the_same_near_misses_the_overlay_does() {
        // Invalid: the reifies sentinel over a NON-triple object — refused under both.
        let mut b = RdfDatasetBuilder::new();
        let (r, o) = (iri(&mut b, "r"), iri(&mut b, "o"));
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, reifies, o, None).unwrap();
        let ds = b.freeze().expect("valid");
        assert!(matches!(
            try_canonicalize(
                &ds,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
        assert!(matches!(
            try_canonicalize_flat_view(
                &*ds,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            ),
            Err(ViewCanonError::Refused(CanonError::ReservedVocabulary(_)))
        ));

        // The neighbouring VALID case: the exact folded shape (a triple-term object)
        // is ADMITTED under flat too, and lowers instead of refusing.
        let mut b = RdfDatasetBuilder::new();
        let (s, pred, o, r) = (
            iri(&mut b, "s"),
            iri(&mut b, "p"),
            iri(&mut b, "o"),
            iri(&mut b, "r"),
        );
        let triple = b.intern_triple(s, pred, o).unwrap();
        let reifies = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, reifies, triple, None).unwrap();
        let ds = b.freeze().expect("valid");
        let flat = try_canonicalize_flat_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("the exact folded shape must be admitted under flat, too");
        assert!(flat.nquads().contains(RDF_REIFIES));
        assert!(!flat.nquads().contains(RESERVED_NAMESPACE));
    }

    // -----------------------------------------------------------------------
    // The public flat-presentation, fault-aware entry points: `try_canonicalize_flat_view`,
    // `try_canonicalize_flat_graph_view`, `check_admissible_flat_view`,
    // `try_flat_digest_view`.
    // -----------------------------------------------------------------------

    /// The refused case: the reserved-vocabulary rule is unchanged by presentation,
    /// so both flat entry points that admit-or-refuse must refuse it typed, exactly
    /// as the overlay family does. The neighbouring VALID case pins the mirror
    /// half: an IRI adjacent to, but outside, [`RESERVED_NAMESPACE`] — used as a
    /// GRAPH name, the position [`the_fold_is_shape_exact_and_its_near_misses_still_refuse`]
    /// never exercises — must be admitted and appear in the output.
    #[test]
    fn flat_entry_points_refuse_reserved_vocabulary_typed_and_admit_a_neighbouring_iri() {
        let mut b = RdfDatasetBuilder::new();
        let (r, o) = (iri(&mut b, "r"), iri(&mut b, "o"));
        let bad = b.intern_iri(SENTINEL_REIFIES).unwrap();
        b.push_quad(r, bad, o, None).unwrap();
        let ds = b.freeze().expect("valid");

        match try_canonicalize_flat_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(ViewCanonError::Refused(CanonError::ReservedVocabulary(err))) => {
                assert_eq!(err.iri(), SENTINEL_REIFIES);
            }
            other => panic!("expected a typed reserved-vocabulary refusal; got {other:?}"),
        }
        assert!(
            matches!(
                check_admissible_flat_view(&*ds),
                Err(ViewCanonError::Refused(CanonError::ReservedVocabulary(_)))
            ),
            "check_admissible_flat_view must refuse the same input the same way"
        );

        // The neighbour: outside `RESERVED_NAMESPACE` (`urn:purrdf:rdfc:`) even
        // though it shares two path segments with it.
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let neighbour_graph = b.intern_iri("urn:purrdf:other:annotation").unwrap();
        b.push_quad(s, p, o, Some(neighbour_graph)).unwrap();
        let ds = b.freeze().expect("valid");

        let admitted = try_canonicalize_flat_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("an IRI outside the reserved namespace must be admitted");
        assert!(
            admitted.nquads().contains("<urn:purrdf:other:annotation>"),
            "the neighbouring graph name must appear in the output: {}",
            admitted.nquads()
        );
        assert!(check_admissible_flat_view(&*ds).is_ok());
    }

    /// The exact W3C RDFC-1.0 `test074` poison shape, reproduced natively: `n`
    /// mutually symmetric blank nodes, every ORDERED pair (including self-loops)
    /// linked by the same predicate — a complete symmetric digraph. `n = 10` is the
    /// documented minimal shape (see `crates/rdf/tests/gts_certify.rs`'s
    /// `poison_symmetric_source`, and `crates/rdf/tests/rdfc_w3c.rs`'s heavy-offgate
    /// `test074`) that exceeds [`RDFC_V2_CORPUS_POLICY`] (a single ambiguous hash group of
    /// 10 mutually-symmetric blanks contributes up to `10! = 3,628,800` permutations
    /// to one `hash_n_degree` call) while its blank COUNT stays nowhere near any
    /// count-based pre-reject a caller might apply upstream of this module.
    fn poison_symmetric_dataset(n: usize) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = iri(&mut b, "p");
        let blanks: Vec<TermId> = (0..n)
            .map(|i| {
                b.intern_blank(&format!("e{i}"), BlankScope::DEFAULT)
                    .unwrap()
            })
            .collect();
        for &a in &blanks {
            for &c in &blanks {
                b.push_quad(a, p, c, None).unwrap();
            }
        }
        b.freeze().expect("valid")
    }

    /// A LEGITIMATE, non-symmetric neighbour of [`poison_symmetric_dataset`]:
    /// `pairs` independent symmetric blank-node PAIRS, each tied to its own unique
    /// ground anchor so pairs are mutually distinguishable (no CROSS-pair symmetry)
    /// while remaining internally ambiguous — RDFC-1.0's simplest automorphism
    /// shape (see [`symmetric_ring_resolves_deterministically`]). Each pair's
    /// n-degree resolution is O(1), so the total search stays far under
    /// [`RDFC_V2_CORPUS_POLICY`] regardless of `pairs`: a graph that merely LOOKS
    /// expensive (many blanks) must not be refused for the reason the genuinely
    /// poisoned shape above is — the over-refusal mirror of the poison case.
    fn large_non_symmetric_dataset(pairs: u32) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let link = iri(&mut b, "link");
        for i in 0..pairs {
            let anchor = iri(&mut b, &format!("anchor{i}"));
            let x = b
                .intern_blank(&format!("x{i}"), BlankScope::DEFAULT)
                .unwrap();
            let y = b
                .intern_blank(&format!("y{i}"), BlankScope::DEFAULT)
                .unwrap();
            b.push_quad(anchor, link, x, None).unwrap();
            b.push_quad(anchor, link, y, None).unwrap();
            b.push_quad(x, link, y, None).unwrap();
            b.push_quad(y, link, x, None).unwrap();
        }
        b.freeze().expect("valid")
    }

    /// Budget exhaustion refuses typed through the public flat entry point, exactly
    /// as [`try_canonicalize_view`] does for the overlay; the paired valid
    /// neighbour — legitimately large, but not globally symmetric — stays green
    /// through the SAME entry point.
    #[test]
    fn try_canonicalize_flat_view_refuses_budget_exhaustion_and_a_large_neighbour_stays_green() {
        let poison = poison_symmetric_dataset(10);
        match try_canonicalize_flat_view(
            &*poison,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(ViewCanonError::Refused(CanonError::BudgetExceeded(err))) => {
                assert_eq!(err.blank_count, 10);
            }
            other => panic!("expected a typed budget-exceeded refusal; got {other:?}"),
        }

        let large = large_non_symmetric_dataset(200);
        let admitted = try_canonicalize_flat_view(
            &*large,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("a large non-symmetric graph must not be refused for budget reasons");
        assert_ne!(admitted.nquads(), "");
        assert_eq!(
            admitted.label_count(),
            400,
            "every pair's two blanks get a label"
        );
    }

    /// `try_canonicalize_flat_view` accepts `RdfDataset` directly AND `Arc<RdfDataset>`
    /// — both satisfy `FallibleDatasetView` (the latter via the blanket `Arc<T>`
    /// impl), both with `Error = Infallible`, and both must produce byte-identical
    /// output for the same content.
    #[test]
    fn try_canonicalize_flat_view_accepts_both_rdfdataset_and_arc_rdfdataset() {
        let arc_ds = presentation_fixture();
        let owned_ds = Arc::try_unwrap(presentation_fixture())
            .expect("a freshly built, singly-owned dataset must unwrap");
        let via_arc = try_canonicalize_flat_view(
            &arc_ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        let via_owned = try_canonicalize_flat_view(
            &owned_ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        assert_eq!(via_arc.nquads(), via_owned.nquads());
    }

    /// A two-graph fixture: graph `gA` carries a reifier, an annotation on it, and
    /// an ordinary quad (the same three-row shape [`presentation_fixture`]
    /// exercises); graph `gB` carries unrelated content the graph scope must not
    /// admit.
    fn two_graph_flat_fixture() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let ga = iri(&mut b, "gA");
        let gb = iri(&mut b, "gB");
        let (s, pred, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let reifier = b.intern_blank("r", BlankScope::DEFAULT).unwrap();
        let triple = b.intern_triple(s, pred, o).unwrap();
        b.push_reifier_in_graph(reifier, triple, Some(ga)).unwrap();
        let conf = iri(&mut b, "confidence");
        let score = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_annotation_in_graph(reifier, conf, score, Some(ga))
            .unwrap();
        let (os, op, oo) = (iri(&mut b, "os"), iri(&mut b, "op"), iri(&mut b, "oo"));
        b.push_quad(os, op, oo, Some(ga)).unwrap();
        let (bs, bp, bo) = (iri(&mut b, "bs"), iri(&mut b, "bp"), iri(&mut b, "bo"));
        b.push_quad(bs, bp, bo, Some(gb)).unwrap();
        b.freeze().expect("valid")
    }

    /// Composition sanity: `try_canonicalize_flat_graph_view` on graph A equals
    /// `try_canonicalize_flat_view` on a dataset containing only graph A's rows
    /// (`project_graph`, already graph-erased) — the same relationship the
    /// overlay family's `graph_scoped_canonicalization_matches_the_named_graph_projection`
    /// pins, held under the flat presentation instead.
    #[test]
    fn flat_graph_scope_is_flat_dataset_scope_composed_with_projection() {
        let ds = two_graph_flat_fixture();
        let graph = "http://example.org/gA";
        let projected = ds.project_graph(Some(&crate::RdfTerm::iri(graph))).unwrap();
        let via_projection = try_canonicalize_flat_view(
            &projected,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible");
        let via_graph_scope = try_canonicalize_flat_graph_view(
            &*ds,
            graph,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible");
        assert_eq!(via_graph_scope.nquads(), via_projection.nquads());
        assert!(
            !via_graph_scope.nquads().contains("<http://example.org/bs>"),
            "graph B's content must not leak into graph A's scope: {}",
            via_graph_scope.nquads()
        );
    }

    /// `try_flat_digest_view` is exactly hashing `try_canonicalize_flat_view`'s
    /// `nquads` under the same algorithm — the flat sibling of the law
    /// `try_graph_digest_view` states for the overlay's per-graph
    /// digest, held here over the whole-dataset flat digest instead.
    #[test]
    fn try_flat_digest_view_hashes_the_flat_canonical_document() {
        let ds = presentation_fixture();
        let flat = try_canonicalize_flat_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        let digest = try_flat_digest_view(
            &*ds,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        assert_eq!(digest, ContentDigest::of(flat.nquads().as_bytes()));

        // SHA-384 travels the same seam — and selects ONLY the label-issuance
        // algorithm: the digest over the resulting document is still the
        // unconditional SHA-256 `ContentDigest`, so a Sha384-labelled run's
        // digest length and value are those of `ContentDigest::of`, never a
        // SHA-384 of anything.
        let flat384 = try_canonicalize_flat_view(
            &*ds,
            CanonHash::Sha384,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        let digest384 = try_flat_digest_view(
            &*ds,
            CanonHash::Sha384,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        )
        .expect("admissible fixture");
        assert_eq!(digest384, ContentDigest::of(flat384.nquads().as_bytes()));
    }

    // -----------------------------------------------------------------------
    // Fault closure through the PUBLIC flat entry points: a `FallibleDatasetView`
    // whose backing data faults must never let a `Canonicalized` escape, and must
    // report which checkpoint saw it — the same law
    // `dataset_view::tests::checkpointed_drain` pins directly, exercised here at
    // this module's own public boundary.
    // -----------------------------------------------------------------------

    /// The typed root cause a [`FlatProbeView`] reports once faulted — the same
    /// controllable-status probe pattern `dataset_view`'s own `checkpointed_drain`
    /// tests use (`ProbeView`/`ProbeFault`, private to that module's own test
    /// suite), reproduced here because these public entry points are THIS module's
    /// own fault-closure boundary and need their own instance of the same harness.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FlatProbeFault(&'static str);

    impl std::fmt::Display for FlatProbeFault {
        /// Render the fault message verbatim — the same trivial rendering
        /// `dataset_view::tests::ProbeFault` uses, kept in lock-step because
        /// both exist only to be printed inside a [`ViewCanonError`].
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for FlatProbeFault {}

    impl purrdf_hash::error::StructuredError for FlatProbeFault {
        fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
            visitor.variant("flat-probe-fault");
            visitor.value(
                Some("message"),
                purrdf_hash::error::ErrorValue::Message(self.0),
            );
        }
    }

    /// A [`FallibleDatasetView`] wrapping a real [`RdfDataset`] (so a run reads
    /// genuine content, including the RDF 1.2 side tables) whose
    /// [`operation_status`](FallibleDatasetView::operation_status) is driven by two
    /// independent controls: `pre_faulted`, fixed at construction (the view was
    /// already broken before anyone drained it), and `faulted_by_read`, a `Cell`
    /// flipped by the FIRST read accessor a run touches (the view faults PARTWAY
    /// THROUGH). The entry points under test own their drain closure internally, so
    /// unlike `dataset_view`'s `ProbeView` tests — which inject the fault from the
    /// closure the TEST supplies — the fault here has to be a side effect of being
    /// READ.
    struct FlatProbeView {
        inner: Arc<RdfDataset>,
        pre_faulted: bool,
        faulted_by_read: std::cell::Cell<bool>,
        unlatched_resolution: bool,
        observe_only: bool,
        reads: std::cell::Cell<usize>,
        reservations: std::cell::Cell<usize>,
        shrink_fault: std::cell::Cell<ShrinkFault>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ShrinkFault {
        Disabled,
        Armed,
        Observed,
    }

    struct FlatProbeReservation<'a> {
        live: u64,
        shrink_fault: &'a std::cell::Cell<ShrinkFault>,
    }

    impl crate::WorkspaceReservation for FlatProbeReservation<'_> {
        type Error = FlatProbeFault;

        fn resize(&mut self, bytes: u64) -> Result<(), Self::Error> {
            if bytes < self.live && self.shrink_fault.get() != ShrinkFault::Disabled {
                self.shrink_fault.set(ShrinkFault::Observed);
                return Err(FlatProbeFault("nested scratch cleanup refused"));
            }
            self.live = bytes;
            Ok(())
        }
    }

    impl FlatProbeView {
        /// Already `Failed` at construction: the FIRST checkpoint observes the
        /// fault, so the drain closure must never run at all.
        fn already_failed(inner: Arc<RdfDataset>) -> Self {
            Self {
                inner,
                pre_faulted: true,
                faulted_by_read: std::cell::Cell::new(false),
                unlatched_resolution: false,
                observe_only: false,
                reads: std::cell::Cell::new(0),
                reservations: std::cell::Cell::new(0),
                shrink_fault: std::cell::Cell::new(ShrinkFault::Disabled),
            }
        }

        /// `Ready` at construction, but the FIRST read accessor a run touches flips
        /// it to `Failed` — `Ready` at the first checkpoint, `Failed` by the second.
        fn faults_on_first_read(inner: Arc<RdfDataset>) -> Self {
            Self {
                inner,
                pre_faulted: false,
                faulted_by_read: std::cell::Cell::new(false),
                unlatched_resolution: false,
                observe_only: false,
                reads: std::cell::Cell::new(0),
                reservations: std::cell::Cell::new(0),
                shrink_fault: std::cell::Cell::new(ShrinkFault::Disabled),
            }
        }

        fn observed(inner: Arc<RdfDataset>) -> Self {
            let mut view = Self::faults_on_first_read(inner);
            view.observe_only = true;
            view
        }

        /// Flip the fault latch: called from every row-reading accessor below, never
        /// from a lookup accessor, so `faulted_by_read` records "some row stream was
        /// touched" rather than "the view was touched at all".
        fn mark_read(&self) {
            self.reads.set(self.reads.get() + 1);
            if !self.observe_only && !self.unlatched_resolution {
                self.faulted_by_read.set(true);
            }
        }
    }

    impl DatasetView for FlatProbeView {
        type Id = TermId;
        type ReadError = FlatProbeFault;
        type TermGuard<'a>
            = TermRef<'a, Self::Id>
        where
            Self: 'a;
        type ProbePlan = ();

        fn read_error(&self) -> Option<Self::ReadError> {
            self.operation_status().error().cloned()
        }

        /// A row-reading accessor: trips [`mark_read`](Self::mark_read) before
        /// delegating, so a run that only calls this still faults on its second
        /// checkpoint.
        fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            self.mark_read();
            self.inner.quads()
        }

        /// A point lookup, not a row stream — deliberately does NOT trip
        /// [`mark_read`](Self::mark_read), so a run that only resolves ids the drain
        /// closure already holds never manufactures a fault it didn't earn.
        fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
            self.reads.set(self.reads.get() + 1);
            if self.unlatched_resolution {
                return Err(FlatProbeFault("resolution failed without a sticky cause"));
            }
            self.checked_read(|_| self.inner.as_ref().resolve(id))
        }

        /// A point lookup; does not trip [`mark_read`](Self::mark_read), matching
        /// [`resolve`](Self::resolve).
        fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
            self.reads.set(self.reads.get() + 1);
            self.checked_read(|_| self.inner.as_ref().term_id_by_value(value))
        }

        fn reserve_workspace(
            &self,
            _: u64,
        ) -> Result<impl crate::WorkspaceReservation<Error = Self::ReadError> + '_, Self::ReadError>
        {
            self.reservations.set(self.reservations.get() + 1);
            Ok(FlatProbeReservation {
                live: 0,
                shrink_fault: &self.shrink_fault,
            })
        }

        /// A point lookup; does not trip [`mark_read`](Self::mark_read).
        fn capabilities(&self) -> RdfStoreCapabilities {
            self.inner.capabilities()
        }

        /// No plan differentiation to offer: this probe's `ProbePlan` is `()`, so
        /// every call is a no-op regardless of which slots are bound.
        fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch) {}

        /// Ignores the (unit) plan and falls back to the unindexed
        /// [`quads_for_pattern`](DatasetView::quads_for_pattern) default, which itself
        /// reads through [`quads`](Self::quads) — so this still participates in the
        /// fault-on-read contract without tripping [`mark_read`](Self::mark_read)
        /// twice.
        fn quads_for_pattern_with_plan(
            &self,
            _plan: &(),
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: GraphMatch,
        ) -> impl Iterator<Item = QuadIds> + '_ {
            self.quads_for_pattern(s, p, o, g)
        }

        /// A point lookup; does not trip [`mark_read`](Self::mark_read).
        fn term_count(&self) -> u64 {
            self.inner.term_count()
        }

        /// A row-reading accessor: trips [`mark_read`](Self::mark_read), matching
        /// [`quads`](Self::quads) — the flat presentation's reifier sweep must be able
        /// to fault a run exactly like its base-quad sweep does.
        fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            self.mark_read();
            self.inner.reifier_quads()
        }

        /// A row-reading accessor: trips [`mark_read`](Self::mark_read), matching
        /// [`reifier_quads`](Self::reifier_quads).
        fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            self.mark_read();
            self.inner.annotation_quads()
        }
    }

    impl FallibleDatasetView for FlatProbeView {
        type Error = FlatProbeFault;
        type Evidence = u32;

        /// `Failed` iff EITHER control says so: `pre_faulted` (broken since
        /// construction) or `faulted_by_read` (broken by a row-reading accessor
        /// during this run) — the two controls are independent inputs to one
        /// observable status, never checked separately by a caller.
        fn operation_status(&self) -> ViewOperationStatus<FlatProbeFault, u32> {
            if self.pre_faulted || self.faulted_by_read.get() {
                ViewOperationStatus::Failed {
                    error: FlatProbeFault("the flat probe view faulted"),
                    evidence: 7,
                }
            } else {
                ViewOperationStatus::Ready { evidence: 0 }
            }
        }
    }

    /// A broken provider must fail at the resolution that violates its contract.
    #[test]
    #[should_panic(expected = "DatasetView read_error must retain a failed resolution")]
    fn canonicalization_rejects_a_reader_that_discards_its_resolution_failure() {
        let mut view = FlatProbeView::faults_on_first_read(presentation_fixture());
        view.unlatched_resolution = true;
        assert!(
            try_canonicalize_view(
                &view,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .is_err(),
            "a failed source must never publish a canonical result"
        );
    }

    /// A view already `Failed` at the FIRST checkpoint is refused before the run
    /// ever starts — the `Before` checkpoint's error and evidence are returned.
    #[test]
    fn try_canonicalize_flat_view_refuses_a_view_already_failed_before_the_drain() {
        let view = FlatProbeView::already_failed(presentation_fixture());
        match try_canonicalize_flat_view(
            &view,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(ViewCanonError::NotReady {
                checkpoint,
                error,
                evidence,
            }) => {
                assert_eq!(checkpoint, DrainCheckpoint::Before);
                assert_eq!(error, FlatProbeFault("the flat probe view faulted"));
                assert_eq!(evidence, 7);
            }
            other => panic!("expected NotReady at the Before checkpoint; got {other:?}"),
        }
    }

    /// A view `Ready` at the first checkpoint but faulted by the second — the run
    /// faulted partway through — is refused with the `After` checkpoint's error and
    /// evidence, and NO `Canonicalized` escapes even though the run completed.
    #[test]
    fn try_canonicalize_flat_view_refuses_a_view_that_faults_mid_run_and_publishes_nothing() {
        let view = FlatProbeView::faults_on_first_read(presentation_fixture());
        match try_canonicalize_flat_view(
            &view,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
        ) {
            Err(ViewCanonError::NotReady {
                checkpoint,
                error,
                evidence,
            }) => {
                assert_eq!(checkpoint, DrainCheckpoint::After);
                assert_eq!(error, FlatProbeFault("the flat probe view faulted"));
                assert_eq!(evidence, 7);
            }
            other => panic!(
                "expected a NotReady refusal at the After checkpoint, with no \
                 Canonicalized escaping; got {other:?}"
            ),
        }
    }

    /// The same fault closure through `check_admissible_flat_view`, which drains
    /// the reserved-vocabulary sweep alone rather than the full canonical run.
    #[test]
    fn check_admissible_flat_view_refuses_a_view_that_faults_mid_run() {
        let view = FlatProbeView::faults_on_first_read(presentation_fixture());
        match check_admissible_flat_view(&view) {
            Err(ViewCanonError::NotReady { checkpoint, .. }) => {
                assert_eq!(checkpoint, DrainCheckpoint::After);
            }
            other => panic!("expected NotReady at the After checkpoint; got {other:?}"),
        }
    }

    #[derive(Debug)]
    struct CanonStopAfter(std::sync::atomic::AtomicUsize);

    impl CanonStopAfter {
        fn new(polls: usize) -> Self {
            Self(std::sync::atomic::AtomicUsize::new(polls))
        }
    }

    impl crate::StopSignal for CanonStopAfter {
        fn stopped(&self) -> bool {
            use std::sync::atomic::Ordering::Relaxed;
            self.0
                .try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)))
                .expect("the update always supplies a value")
                == 0
        }
    }

    #[test]
    fn relabel_refusal_attributes_initial_permutation_and_child_boundaries() {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = iri(&mut builder, "link");
        let x = builder.intern_blank("x", BlankScope::DEFAULT).unwrap();
        let y = builder.intern_blank("y", BlankScope::DEFAULT).unwrap();
        for name in ["g0", "g1", "g2"] {
            let graph = iri(&mut builder, name);
            builder.push_quad(x, predicate, y, Some(graph)).unwrap();
            builder.push_quad(y, predicate, x, Some(graph)).unwrap();
        }
        let dataset = builder.freeze().expect("valid reciprocal graph fixture");
        let stats = RdfcGroupStats {
            occurrences: 3,
            distinct: 1,
        };
        let boundaries = [
            (
                RdfcSearchContext::InitialFrame { root_ordinal: 0 },
                "related group unavailable",
            ),
            (
                RdfcSearchContext::Permutation {
                    root_ordinal: 0,
                    frame_ordinal: 0,
                    depth: 0,
                    group: stats,
                },
                "current group occurrences=3, distinct=1",
            ),
            (
                RdfcSearchContext::ChildFrame {
                    root_ordinal: 0,
                    frame_ordinal: 1,
                    depth: 1,
                    parent_group: stats,
                },
                "parent group occurrences=3, distinct=1",
            ),
        ];
        for (limit, (expected, visible_group)) in boundaries.into_iter().enumerate() {
            let mut control =
                CanonicalizationControl::new(SearchPolicy::Finite(limit as u64), None);
            let position = control.position();
            let error = canonical_relabel_with_mapping(&dataset, &mut control)
                .expect_err("the selected search boundary must refuse");
            assert!(
                error.to_string().contains(visible_group),
                "ordinary Display must retain group attribution through text wrappers"
            );
            let CanonError::BudgetExceeded(budget) = error else {
                panic!("expected a finite search refusal");
            };
            assert_eq!(budget.limit, limit as u64);
            assert_eq!(budget.work.total(), limit as u64);
            assert_eq!(budget.blank_count, 2);
            assert_eq!(budget.context, expected);
            let (observed_position, observation) = control
                .last_rdfc_refusal()
                .expect("a finite RDFC refusal retains its observation");
            assert_eq!(observed_position, position);
            assert_eq!(
                observation.first_degree_group,
                Some(RdfcRootProgress {
                    first_degree_group_size: 2,
                    completed_root_searches: 0,
                })
            );
            let expected_path = if limit == 0 {
                RdfcActivePath::UnbuiltRoot
            } else {
                RdfcActivePath::Active {
                    root_group: stats,
                    largest_group: RdfcActiveGroup {
                        frame_ordinal: 0,
                        depth: 0,
                        group: stats,
                    },
                }
            };
            assert_eq!(observation.path, expected_path);
            let empty = RdfcGroupStats {
                occurrences: 0,
                distinct: 0,
            };
            let expected_groups = (limit != 0).then(|| {
                let group = RdfcGroupObservation {
                    active: RdfcActiveGroup {
                        frame_ordinal: 0,
                        depth: 0,
                        group: stats,
                    },
                    labels: RdfcGroupLabels {
                        canonical: empty,
                        temporary: empty,
                        unissued: stats,
                    },
                    candidate: (limit == 2).then_some(RdfcCandidateProgress {
                        pending_child: true,
                        remaining_children: 0,
                    }),
                    has_chosen_path: false,
                };
                RdfcGroupObservations {
                    at_refusal: group,
                    root: group,
                    largest: group,
                }
            });
            assert_eq!(observation.groups, expected_groups);
            if limit != 0 {
                let visible = observation.to_string();
                assert!(visible.contains("unissued occurrences=3, distinct=1"));
                if limit == 2 {
                    assert!(
                        visible
                            .contains("pending child=true, remaining children excluding pending=0")
                    );
                }
            }
            let receipt = &control.receipts()[0];
            assert_eq!(receipt.work, budget.work);
            assert_eq!(receipt.observed_refusal, Some(SearchRefusal::Limit));
            assert!(!receipt.completed);
        }
    }

    #[test]
    fn refusal_observation_retains_wider_ancestors_and_follows_joined_run_identity() {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = iri(&mut builder, "link");
        let blanks = ["x", "y", "z", "w"]
            .map(|label| builder.intern_blank(label, BlankScope::DEFAULT).unwrap());
        for index in 0..blanks.len() {
            let left = blanks[index];
            let right = blanks[(index + 1) % blanks.len()];
            builder.push_quad(left, predicate, right, None).unwrap();
            builder.push_quad(right, predicate, left, None).unwrap();
        }
        let cycle = builder.freeze().expect("valid reciprocal cycle");
        // One candidate for each root's final known-label group gives 136 events.
        // The 139-event ceiling detects a return to the 140-event full enumeration.
        let mut complete = CanonicalizationControl::new(SearchPolicy::Finite(139), None);
        let canonical = try_canonicalize(&cycle, &mut complete)
            .expect("fixed-label groups admit the cycle within its finite ceiling");
        assert_eq!(complete.receipts()[0].work.total(), 136);
        assert_eq!(
            canonical.nquads(),
            concat!(
                "_:c14n0 <http://example.org/link> _:c14n1 .\n",
                "_:c14n0 <http://example.org/link> _:c14n2 .\n",
                "_:c14n1 <http://example.org/link> _:c14n0 .\n",
                "_:c14n1 <http://example.org/link> _:c14n3 .\n",
                "_:c14n2 <http://example.org/link> _:c14n0 .\n",
                "_:c14n2 <http://example.org/link> _:c14n3 .\n",
                "_:c14n3 <http://example.org/link> _:c14n1 .\n",
                "_:c14n3 <http://example.org/link> _:c14n2 .\n",
            )
        );
        assert_eq!(
            canonical.labels().collect::<BTreeMap<_, _>>(),
            BTreeMap::from([
                (blanks[0], "c14n0"),
                (blanks[1], "c14n1"),
                (blanks[2], "c14n3"),
                (blanks[3], "c14n2"),
            ])
        );

        // Two completed roots each save one final-group event, preserving the
        // same descendant refusal after the first 24 events of the third root.
        let mut control = CanonicalizationControl::new(SearchPolicy::Finite(92), None);
        let first_position = control.position();
        let error = canonical_relabel(&cycle, &mut control).expect_err("finite cycle refusal");
        let CanonError::BudgetExceeded(budget) = error else {
            panic!("expected a finite RDFC refusal");
        };
        let RdfcSearchContext::Permutation {
            root_ordinal,
            frame_ordinal,
            depth: 2,
            group,
        } = budget.context
        else {
            panic!("the refused permutation is below the root and immediate parent");
        };
        assert_eq!(
            group,
            RdfcGroupStats {
                occurrences: 1,
                distinct: 1
            }
        );
        let empty = RdfcGroupStats {
            occurrences: 0,
            distinct: 0,
        };
        let root = RdfcGroupObservation {
            active: RdfcActiveGroup {
                frame_ordinal: root_ordinal,
                depth: 0,
                group: RdfcGroupStats {
                    occurrences: 2,
                    distinct: 2,
                },
            },
            labels: RdfcGroupLabels {
                canonical: empty,
                temporary: empty,
                unissued: RdfcGroupStats {
                    occurrences: 2,
                    distinct: 2,
                },
            },
            candidate: Some(RdfcCandidateProgress {
                pending_child: true,
                remaining_children: 1,
            }),
            has_chosen_path: true,
        };
        let expected = RdfcRefusalObservation {
            first_degree_group: Some(RdfcRootProgress {
                first_degree_group_size: 4,
                completed_root_searches: 2,
            }),
            path: RdfcActivePath::Active {
                root_group: RdfcGroupStats {
                    occurrences: 2,
                    distinct: 2,
                },
                largest_group: RdfcActiveGroup {
                    frame_ordinal: root_ordinal,
                    depth: 0,
                    group: RdfcGroupStats {
                        occurrences: 2,
                        distinct: 2,
                    },
                },
            },
            groups: Some(RdfcGroupObservations {
                at_refusal: RdfcGroupObservation {
                    active: RdfcActiveGroup {
                        frame_ordinal,
                        depth: 2,
                        group,
                    },
                    labels: RdfcGroupLabels {
                        canonical: empty,
                        temporary: group,
                        unissued: empty,
                    },
                    candidate: None,
                    has_chosen_path: false,
                },
                root,
                largest: root,
            }),
        };
        assert_eq!(
            control.last_rdfc_refusal(),
            Some((first_position, expected))
        );

        // A graph receipt must own the exact IRI before any engine work can
        // start. A failed preparation is not a later run and must not erase
        // the observation belonging to the previous finite search.
        let graph = "http://example.org/owned-graph";
        let graph_request = SearchRequest::rdfc(
            CanonHash::Sha256,
            CanonPresentation::Overlay,
            Some(graph),
            CanonOutput::Document,
        );
        let next_position = control.position();
        let storage_refused: Result<(), CanonError> = control.run_with_receipt_storage(
            graph_request,
            &mut purrdf_lex::allocation::Ceiling(0),
            CanonError::Storage,
            |_| panic!("a refused graph receipt must not start a run"),
        );
        assert_eq!(
            storage_refused,
            Err(CanonError::Storage(
                purrdf_lex::allocation::StorageError::AdmissionFailed
            ))
        );
        assert_eq!(control.position(), next_position);
        assert_eq!(
            control.last_rdfc_refusal(),
            Some((first_position, expected))
        );

        let empty = control.fork();
        control.append_completed(empty);
        assert_eq!(
            control.last_rdfc_refusal(),
            Some((first_position, expected))
        );
        let mut child = control.fork();
        assert!(child.last_rdfc_refusal().is_none());
        canonical_relabel(&cycle, &mut child).expect_err("the child has its own finite run");
        let joined_position = control.position();
        control.append_completed(child);
        assert_eq!(
            control.last_rdfc_refusal(),
            Some((joined_position, expected))
        );

        let mut builder = RdfDatasetBuilder::new();
        let (s, p, o) = (
            iri(&mut builder, "s"),
            iri(&mut builder, "p"),
            iri(&mut builder, "o"),
        );
        builder.push_quad(s, p, o, None).unwrap();
        let ground = builder.freeze().expect("valid ground graph");
        let mut child = control.fork();
        canonical_relabel(&ground, &mut child).expect("a ground graph needs no search");
        control.append_completed(child);
        assert!(
            control.last_rdfc_refusal().is_none(),
            "a successful last child clears prior evidence"
        );
        canonical_relabel(&cycle, &mut control).expect_err("a later actual refusal");
        assert!(control.last_rdfc_refusal().is_some());
        canonical_relabel(&ground, &mut control).expect("a later actual success");
        assert!(
            control.last_rdfc_refusal().is_none(),
            "a new successful run clears prior evidence"
        );
    }

    #[test]
    fn caller_policy_reports_exact_search_boundaries_and_independent_runs() {
        let dataset = poison_symmetric_dataset(3);
        let mut unlimited = CanonicalizationControl::new(SearchPolicy::Unlimited, None);
        let expected = try_canonicalize(&dataset, &mut unlimited).unwrap();
        let work = unlimited.receipts()[0].work;
        assert!(work.count(SearchEvent::RdfcFrame) > 0);
        assert!(work.count(SearchEvent::RdfcPermutation) > 0);
        for limit in [0, work.total() - 1, work.total()] {
            let mut control = CanonicalizationControl::new(SearchPolicy::Finite(limit), None);
            // The same finite policy is fresh on each invocation, not an aggregate.
            for _ in 0..2 {
                let result = try_canonicalize(&dataset, &mut control);
                let receipt = control.receipts().last().unwrap();
                assert_eq!(receipt.policy, SearchPolicy::Finite(limit));
                if limit == work.total() {
                    assert_eq!(result.unwrap().nquads(), expected.nquads());
                    assert_eq!(receipt.work, work);
                    assert!(receipt.completed);
                    assert_eq!(receipt.phase, CanonPhase::Output);
                } else {
                    assert!(
                        matches!(result, Err(CanonError::BudgetExceeded(error)) if error.limit == limit && error.work.total() == limit)
                    );
                    assert!(!receipt.completed);
                    assert_eq!(receipt.observed_refusal, Some(SearchRefusal::Limit));
                }
            }
            assert_eq!(control.receipts().len(), 2);
        }
    }

    #[test]
    fn unlimited_search_stops_with_actual_charged_work() {
        let dataset = poison_symmetric_dataset(7);
        let signal = CanonStopAfter::new(10_000);
        let mut control = CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&signal));
        assert!(matches!(
            try_canonicalize(&dataset, &mut control),
            Err(CanonError::Stopped)
        ));
        let receipt = &control.receipts()[0];
        assert!(!receipt.completed);
        assert_eq!(receipt.phase, CanonPhase::Search);
        assert_eq!(receipt.observed_refusal, Some(SearchRefusal::Stopped));
        assert!(receipt.work.count(SearchEvent::RdfcPermutation) > 0);
    }

    #[test]
    fn canonical_digest_stop_and_empty_shortcuts_keep_truthful_output_receipts() {
        use std::sync::atomic::Ordering::Relaxed;
        let dataset = statement_layer_fixture(Spelling::Native);
        let quiet = CanonStopAfter::new(usize::MAX);
        let mut complete = CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&quiet));
        let digest =
            try_canonical_blake3_view(&*dataset, CanonHash::Sha256, &mut complete).unwrap();
        let polls = usize::MAX - quiet.0.load(Relaxed);
        let stop = CanonStopAfter::new(polls - 2);
        let mut stopped = CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&stop));
        assert!(matches!(
            try_canonical_blake3_view(&*dataset, CanonHash::Sha256, &mut stopped),
            Err(CanonError::Stopped)
        ));
        assert_eq!(stopped.receipts()[0].phase, CanonPhase::Output);
        assert!(!stopped.receipts()[0].completed);
        assert_eq!(stopped.receipts()[0].work, complete.receipts()[0].work);
        assert_eq!(
            stopped.receipts()[0].observed_refusal,
            Some(SearchRefusal::Stopped)
        );
        assert!(matches!(
            complete.receipts()[0].configuration,
            SearchConfiguration::Rdfc {
                output: CanonOutput::Blake3Digest,
                profile_version: 3,
                ..
            }
        ));
        let document = try_canonicalize(
            &dataset,
            &mut CanonicalizationControl::new(SearchPolicy::Unlimited, None),
        )
        .unwrap();
        assert_eq!(
            digest,
            *purrdf_hash::blake3::hash(document.nquads().as_bytes()).as_bytes()
        );
        let quiet = CanonStopAfter::new(usize::MAX);
        let mut dual_control = CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&quiet));
        let (dual_document, sha256) =
            try_canonicalize_sha256_view(&*dataset, CanonHash::Sha256, &mut dual_control).unwrap();
        assert_eq!(dual_document.nquads(), document.nquads());
        assert!(dual_document.labels().eq(document.labels()));
        assert_eq!(sha256, ContentDigest::of(document.nquads().as_bytes()));
        assert_eq!(dual_control.receipts().len(), 1);
        assert!(matches!(
            dual_control.receipts()[0].configuration,
            SearchConfiguration::Rdfc {
                output: CanonOutput::DocumentSha256Digest,
                ..
            }
        ));
        let stop = CanonStopAfter::new(usize::MAX - quiet.0.load(Relaxed) - 2);
        let mut stopped = CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&stop));
        assert!(matches!(
            try_canonicalize_sha256_view(&*dataset, CanonHash::Sha256, &mut stopped),
            Err(CanonError::Stopped)
        ));
        assert_eq!(stopped.receipts()[0].phase, CanonPhase::Output);
        assert!(!stopped.receipts()[0].completed);
        let mut zero = CanonicalizationControl::new(SearchPolicy::Finite(0), None);
        let empty = try_canonicalize_graph_view(
            &*dataset,
            "http://example.org/absent",
            CanonHash::Sha384,
            &mut zero,
        )
        .unwrap();
        assert_eq!(empty.nquads(), "");
        assert_eq!(zero.receipts()[0].phase, CanonPhase::Output);
        assert_eq!(zero.receipts()[0].work.total(), 0);
        let no_rows = RdfDatasetBuilder::new().freeze().unwrap();
        assert!(!crate::datasets_isomorphic(&*dataset, &*no_rows, &mut zero).unwrap());
        assert_eq!(
            zero.receipts()[1].configuration,
            SearchConfiguration::ComparisonPreparation
        );
        assert_eq!(zero.receipts()[1].phase, CanonPhase::Preparation);
        assert_eq!(zero.receipts()[1].work.total(), 0);

        // A comparison must observe cancellation during its count/blank scans,
        // before it can publish either an unequal shortcut or canonical equality.
        for after_checks in [0, 2] {
            for diff in [false, true] {
                let signal = CanonStopAfter::new(after_checks);
                let mut control =
                    CanonicalizationControl::new(SearchPolicy::Unlimited, Some(&signal));
                let result = if diff {
                    crate::dataset_diff(&*dataset, &*dataset, &mut control)
                        .map(|diff| diff.isomorphic)
                } else {
                    crate::datasets_isomorphic(&*dataset, &*dataset, &mut control)
                };
                assert!(matches!(result, Err(CanonError::Stopped)));
                assert_eq!(control.receipts().len(), 1);
                let receipt = &control.receipts()[0];
                assert_eq!(
                    receipt.configuration,
                    SearchConfiguration::ComparisonPreparation
                );
                assert_eq!(receipt.phase, CanonPhase::Preparation);
                assert_eq!(receipt.work.total(), 0);
                assert_eq!(receipt.observed_refusal, Some(SearchRefusal::Stopped));
                assert!(!receipt.completed);
            }
        }
    }

    /// A stop is operational refusal even for an empty or malformed source.
    #[test]
    fn controlled_canonicalization_stops_before_source_admission() {
        let empty = RdfDatasetBuilder::new().freeze().unwrap();
        let error = try_canonicalize_view(
            &*empty,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, Some(&CanonStopAfter::new(0))),
        )
        .unwrap_err();
        assert!(matches!(error, CanonError::Stopped));
        let capture = purrdf_testkit::error_capture::Capture::read(&error);
        assert_eq!(capture.code, "canonical-stopped");
        assert_eq!(
            error.to_string(),
            "canonicalization was stopped by the caller"
        );
        assert!(std::error::Error::source(&error).is_none());
        let mut builder = RdfDatasetBuilder::new();
        let bad = builder.intern_iri("urn:purrdf:rdfc:forbidden").unwrap();
        let p = iri(&mut builder, "p");
        builder.push_quad(bad, p, p, None).unwrap();
        let malformed = builder.freeze().unwrap();
        assert!(matches!(
            try_canonicalize_view(
                &*malformed,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(
                    RDFC_V2_CORPUS_POLICY,
                    Some(&CanonStopAfter::new(0))
                )
            ),
            Err(CanonError::Stopped)
        ));
        assert!(matches!(
            try_canonicalize_view(
                &*malformed,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(
                    RDFC_V2_CORPUS_POLICY,
                    Some(&CanonStopAfter::new(usize::MAX))
                )
            ),
            Err(CanonError::ReservedVocabulary(_))
        ));
    }

    /// RDF 1.2 overlay identity and both standard hash choices are unchanged.
    #[test]
    fn controlled_canonicalization_preserves_complete_bytes_and_labels() {
        for spelling in [Spelling::Native, Spelling::Lowered] {
            let dataset = statement_layer_fixture(spelling);
            for hash in [CanonHash::Sha256, CanonHash::Sha384] {
                let expected = try_canonicalize_view(
                    &*dataset,
                    hash,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
                )
                .unwrap();
                let actual = try_canonicalize_view(
                    &*dataset,
                    hash,
                    &mut CanonicalizationControl::new(
                        RDFC_V2_CORPUS_POLICY,
                        Some(&CanonStopAfter::new(usize::MAX)),
                    ),
                )
                .unwrap();
                assert_eq!(actual.nquads(), expected.nquads());
                assert!(actual.labels().eq(expected.labels()));
                assert_eq!(actual.presentation(), expected.presentation());
            }
        }
    }

    /// Batch groups, oversized scalar neighbors and a partial tail preserve the
    /// complete RDFC result on both the normal and stack-limited paths.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn first_degree_batch_preserves_bytes_on_a_small_stack() {
        use purrdf_hash::dispatch::{assert_required_available, host_advertises};
        use purrdf_hash::sha2::{Sha256Batch, Sha256BatchBackend};

        let required = assert_required_available("sha256-batch", |path| match path {
            Sha256BatchBackend::Portable => true,
            Sha256BatchBackend::X86Avx512 => {
                cfg!(target_arch = "x86_64") && host_advertises(&["avx512f", "avx512bw"])
            }
        });
        if required.contains(&Sha256BatchBackend::X86Avx512) {
            assert!(
                Sha256Batch::is_parallel()
                    && purrdf_stack::remaining() >= purrdf_stack::MARGIN_BYTES + 32 * 1024,
                "the required RDFC batch route needs AVX-512 and a normal thread stack"
            );
        }
        let mut builder = RdfDatasetBuilder::new();
        let predicate = iri(&mut builder, "edge");
        for index in 0..2 * Sha256Batch::CAPACITY + 7 {
            let blank = builder
                .intern_blank(&format!("blank{index}"), BlankScope(0))
                .unwrap();
            let identifier = if index == Sha256Batch::CAPACITY + 4 {
                "x".repeat(Sha256Batch::MAX_INPUT_LEN + 1)
            } else {
                format!("object{index}")
            };
            let object = iri(&mut builder, &identifier);
            builder.push_quad(blank, predicate, object, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let canonicalize = || {
            try_canonicalize_view(
                &*dataset,
                CanonHash::Sha256,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
            )
            .unwrap()
        };
        let expected = canonicalize();
        let actual = purrdf_stack::on_stack_scoped(purrdf_stack::MARGIN_BYTES, canonicalize)
            .expect("the small-stack canonicalization fits");
        assert_eq!(actual.nquads(), expected.nquads());
        assert!(actual.labels().eq(expected.labels()));
    }

    /// An interrupted incidence pass cannot publish a partial prepared inventory.
    #[test]
    fn controlled_canonicalization_unwinds_during_component_collection() {
        let dataset = poison_symmetric_dataset(6);
        let signal = CanonStopAfter::new(12);
        let run = SearchRun::new(SearchPolicy::Unlimited, Some(&signal));
        let mut state = CanonState::new(
            &*dataset,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
        let mut memory = Memory::new(&mut storage);
        assert!(matches!(
            memory.try_scope(|memory| state.collect_incidence(memory)),
            Err(CanonError::Stopped)
        ));
        assert_eq!(state.blanks, []);
    }

    /// Deep n-degree traversal suspends owned issuers without native recursion.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn n_degree_chain_uses_heap_frames_on_a_small_native_stack() {
        purrdf_stack::on_stack(128 * 1024, || {
            const COUNT: usize = 256;
            let mut builder = RdfDatasetBuilder::new();
            let predicate = iri(&mut builder, "edge");
            let blanks: Vec<_> = (0..COUNT)
                .map(|index| {
                    builder
                        .intern_blank(&format!("chain{index}"), BlankScope(0))
                        .unwrap()
                })
                .collect();
            for pair in blanks.windows(2) {
                builder
                    .push_quad(pair[0], predicate, pair[1], None)
                    .unwrap();
            }
            let dataset = builder.freeze().unwrap();
            let run = SearchRun::new(SearchPolicy::Unlimited, None);
            let mut state = CanonState::new(
                &*dataset,
                CanonScope::Dataset,
                CanonPresentation::Overlay,
                CanonHash::Sha256,
                &run,
            );
            let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
            let mut memory = Memory::new(&mut storage);
            let footprints = state.collect_incidence(&mut memory).unwrap();
            for &blank in &state.blanks {
                let hash = first_degree_of(&state, blank, &footprints).unwrap();
                state.first_degree.push(hash);
            }
            let mut issuer = IdIssuer::new(TEMP_PREFIX, true);
            issuer.issue(blanks[0], &mut memory).unwrap();
            let (_, issuer) = state
                .hash_n_degree(blanks[0], issuer, &footprints, &mut memory)
                .unwrap();
            state.release_incidence(footprints, &mut memory).unwrap();
            assert_eq!(issuer.order(), blanks);
            issuer.release(&mut memory).unwrap();
            // One entry per blank, plus one permutation at each endpoint
            // and two at each internal node: COUNT + 2 * (COUNT - 1).
            assert_eq!(state.run.work().total(), 3 * COUNT as u64 - 2);
        })
        .unwrap();
    }

    /// Cancellation reaches the exponential search, rather than only its entry.
    #[test]
    fn controlled_canonicalization_unwinds_inside_permutation_search() {
        let dataset = poison_symmetric_dataset(7);
        let signal = CanonStopAfter::new(usize::MAX);
        let run = SearchRun::new(SearchPolicy::Unlimited, Some(&signal));
        let mut state = CanonState::new(
            &*dataset,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
        let mut memory = Memory::new(&mut storage);
        let footprints = state.collect_incidence(&mut memory).unwrap();
        for &blank in &state.blanks {
            let hash = first_degree_of(&state, blank, &footprints).unwrap();
            state.first_degree.push(hash);
        }
        signal.0.store(1000, std::sync::atomic::Ordering::Relaxed);
        let blank = state.blanks[0];
        assert!(matches!(
            memory.try_scope(|memory| {
                let mut issuer = IdIssuer::new(TEMP_PREFIX, true);
                issuer.issue(blank, memory)?;
                state.hash_n_degree(blank, issuer, &footprints, memory)
            }),
            Err(CanonError::Stopped)
        ));
        assert!(
            state.run.work().total() > 1,
            "the search reached permutation work"
        );
        state.release_incidence(footprints, &mut memory).unwrap();
    }

    struct MemoFixture {
        view: FlatProbeView,
        root: TermId,
        branches: [TermId; 6],
        tails: [TermId; 6],
        unrelated: TermId,
    }

    fn memo_fixture() -> MemoFixture {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = iri(&mut builder, "link");
        let anchor = iri(&mut builder, "anchor");
        let root = builder.intern_blank("root", BlankScope::DEFAULT).unwrap();
        let branches = std::array::from_fn(|index| {
            builder
                .intern_blank(&format!("branch{index}"), BlankScope::DEFAULT)
                .unwrap()
        });
        let tails = std::array::from_fn(|index| {
            builder
                .intern_blank(&format!("tail{index}"), BlankScope::DEFAULT)
                .unwrap()
        });
        let unrelated = builder
            .intern_blank("unrelated", BlankScope::DEFAULT)
            .unwrap();
        for (&branch, &tail) in branches.iter().zip(&tails) {
            builder.push_quad(root, predicate, branch, None).unwrap();
            builder.push_quad(branch, predicate, tail, None).unwrap();
            builder.push_quad(tail, predicate, anchor, None).unwrap();
        }
        builder
            .push_quad(unrelated, predicate, anchor, None)
            .unwrap();
        MemoFixture {
            view: FlatProbeView::observed(builder.freeze().unwrap()),
            root,
            branches,
            tails,
            unrelated,
        }
    }

    fn memo_entry<S: Admission + ?Sized>(
        root: TermId,
        branches: impl IntoIterator<Item = TermId>,
        memory: &mut Memory<'_, S>,
    ) -> IdIssuer<TermId> {
        let mut issuer = IdIssuer::new(TEMP_PREFIX, true);
        issuer.issue(root, memory).unwrap();
        for id in branches {
            issuer.issue(id, memory).unwrap();
        }
        issuer
    }

    /// Arms share only their issued root unless an explicit tail-to-arm edge couples them.
    fn search_star(
        order: &[usize],
        coupled: &[(usize, usize)],
    ) -> (Arc<RdfDataset>, TermId, Vec<TermId>) {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = iri(&mut builder, "link");
        let root = builder
            .intern_blank(&format!("root{}", order[0]), BlankScope::DEFAULT)
            .unwrap();
        let mut branches = BTreeMap::new();
        let mut tails = BTreeMap::new();
        for &index in order {
            branches.insert(
                index,
                builder
                    .intern_blank(&format!("arm{index}_{}", order[0]), BlankScope::DEFAULT)
                    .unwrap(),
            );
            tails.insert(
                index,
                builder
                    .intern_blank(&format!("tip{index}_{}", order[0]), BlankScope::DEFAULT)
                    .unwrap(),
            );
        }
        for &index in order {
            let anchor = iri(&mut builder, &format!("anchor{index}"));
            builder
                .push_quad(root, predicate, branches[&index], None)
                .unwrap();
            builder
                .push_quad(branches[&index], predicate, tails[&index], None)
                .unwrap();
            builder
                .push_quad(tails[&index], predicate, anchor, None)
                .unwrap();
        }
        for &(tail, branch) in coupled {
            builder
                .push_quad(tails[&tail], predicate, branches[&branch], None)
                .unwrap();
        }
        let blanks = std::iter::once(root)
            .chain(branches.values().copied())
            .chain(tails.values().copied())
            .collect();
        (builder.freeze().unwrap(), root, blanks)
    }

    /// A ten-arm independent group must finish under the unchanged finite policy;
    /// coupled neighbours must retain their suffix dependencies and exact source mapping.
    #[test]
    fn separable_star_and_coupled_neighbour_preserve_canonical_source_identity() {
        for (count, coupled) in [(10, Vec::new()), (4, vec![(0, 1), (1, 2), (2, 3), (3, 0)])] {
            let mut results = Vec::new();
            for order in [
                (0..count).collect::<Vec<_>>(),
                (0..count).rev().collect::<Vec<_>>(),
            ] {
                let (dataset, root, blanks) = search_star(&order, &coupled);
                let run = SearchRun::new(RDFC_V2_CORPUS_POLICY, None);
                let mut state = CanonState::new(
                    dataset.as_ref(),
                    CanonScope::Dataset,
                    CanonPresentation::Overlay,
                    CanonHash::Sha256,
                    &run,
                );
                let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
                let mut memory = Memory::new(&mut storage);
                let footprints = state.collect_incidence(&mut memory).unwrap();
                for &id in &state.blanks {
                    let hash = first_degree_of(&state, id, &footprints).unwrap();
                    state.first_degree.push(hash);
                }
                let mut entry = IdIssuer::new(TEMP_PREFIX, true);
                entry.issue(root, &mut memory).unwrap();
                let (hash, issuer) = state
                    .hash_n_degree(root, entry, &footprints, &mut memory)
                    .expect("the selected star must complete within the finite corpus policy");
                let source_labels: Vec<_> = blanks
                    .iter()
                    .map(|&id| {
                        issuer
                            .issued_for(id)
                            .expect("each source blank is issued")
                            .to_owned()
                    })
                    .collect();
                issuer.release(&mut memory).unwrap();
                state.release_incidence(footprints, &mut memory).unwrap();
                assert_eq!(memory.admitted_bytes(), 0);

                let mapped = canonical_relabel_with_mapping(
                    &dataset,
                    &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
                )
                .expect("canonical source mapping");
                let mapped_terms: Vec<_> = blanks
                    .iter()
                    .map(|&id| mapped.dataset().term_value(mapped.map_term(id).unwrap()))
                    .collect();
                results.push((
                    hash,
                    source_labels,
                    canon(&dataset).nquads().to_owned(),
                    mapped_terms,
                ));
            }
            assert!(results[0].0 == results[1].0, "isomorphic n-degree hashes");
            assert_eq!(
                results[0].1, results[1].1,
                "source issuance survives relabeling"
            );
            assert_eq!(
                results[0].2, results[1].2,
                "canonical output survives source order"
            );
            assert_eq!(
                results[0].3, results[1].3,
                "exact source-to-canonical mapping"
            );
        }
    }

    /// Other preissued branches do not replace the caller's prefix, while focus
    /// label, reached frontier labels and the next temporary counter remain key inputs.
    #[test]
    fn unknown_subsearch_reuse_preserves_caller_prefix_and_exact_context() {
        let fixture = memo_fixture();
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let mut state = CanonState::new(
            &fixture.view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
        let mut memory = Memory::new(&mut storage);
        let footprints = state.collect_incidence(&mut memory).unwrap();
        for &id in &state.blanks {
            let hash = first_degree_of(&state, id, &footprints).unwrap();
            state.first_degree.push(hash);
        }
        let entry = memo_entry(fixture.root, fixture.branches, &mut memory);
        let search_entry = memo_entry(fixture.root, fixture.branches, &mut memory);
        let (hash, completed) = state
            .hash_n_degree(fixture.branches[0], search_entry, &footprints, &mut memory)
            .unwrap();
        let mut memo = memo::Memo::new(&footprints).unwrap();
        memo.completed(
            &state,
            (fixture.branches[0], hash),
            &completed,
            entry.order().len(),
            &mut memory,
            |_| {},
        )
        .unwrap();
        completed.release(&mut memory).unwrap();
        let mut order = fixture.branches;
        order.swap(4, 5);
        let alternate = memo_entry(fixture.root, order, &mut memory);
        let alternate_search = memo_entry(fixture.root, order, &mut memory);
        let (expected_hash, expected) = state
            .hash_n_degree(
                fixture.branches[0],
                alternate_search,
                &footprints,
                &mut memory,
            )
            .unwrap();
        let mut replayed = memo_entry(fixture.root, order, &mut memory);
        state
            .n_degree_frame(
                fixture.branches[0],
                &replayed,
                &footprints,
                &mut memory,
                || {
                    (
                        RdfcSearchContext::InitialFrame {
                            root_ordinal: state.blank_ordinal(fixture.branches[0]),
                        },
                        RdfcActivePath::UnbuiltRoot,
                        None,
                    )
                },
            )
            .unwrap();
        let reads = fixture.view.reads.get();
        let work = run.work();
        assert!(
            memo.lookup(
                &state,
                fixture.branches[0],
                &mut replayed,
                &mut memory,
                |_| {},
            )
            .unwrap()
                == Some(hash)
        );
        assert_eq!(
            fixture.view.reads.get(),
            reads,
            "resident reuse performs no source reads"
        );
        assert_eq!(run.work(), work, "replay adds no search charges");
        assert_eq!(
            &replayed.order()[..alternate.order().len()],
            alternate.order()
        );
        assert!(hash == expected_hash);
        assert_eq!(replayed.order(), expected.order());
        assert_eq!(replayed.issued, expected.issued);
        assert_eq!(
            &replayed.order()[alternate.order().len()..],
            &[fixture.tails[0]]
        );
        for issuer in [alternate, replayed, expected] {
            issuer.release(&mut memory).unwrap();
        }

        let mut frontier_order = fixture.branches;
        frontier_order[5] = fixture.tails[0];
        let newly_labeled_tail = memo_entry(fixture.root, frontier_order, &mut memory);
        let mut focus_order = fixture.branches;
        focus_order.swap(0, 1);
        let changed_focus = memo_entry(fixture.root, focus_order, &mut memory);
        let mut changed_frontier = IdIssuer::new(TEMP_PREFIX, true);
        for id in [fixture.branches[1], fixture.branches[0], fixture.root]
            .into_iter()
            .chain(fixture.branches[2..].iter().copied())
        {
            changed_frontier.issue(id, &mut memory).unwrap();
        }
        let mut changed_counter = entry;
        changed_counter
            .issue(fixture.unrelated, &mut memory)
            .unwrap();
        for (name, mut issuer) in [
            ("new frontier", newly_labeled_tail),
            ("focus label", changed_focus),
            ("frontier label", changed_frontier),
            ("next counter", changed_counter),
        ] {
            assert!(
                memo.lookup(
                    &state,
                    fixture.branches[0],
                    &mut issuer,
                    &mut memory,
                    |_| {},
                )
                .unwrap()
                .is_none(),
                "a changed {name} must miss"
            );
            issuer.release(&mut memory).unwrap();
        }
        memo.release(&mut memory).unwrap();
        let mut seed = IdIssuer::new(TEMP_PREFIX, true);
        seed.issue(fixture.root, &mut memory).unwrap();
        let (_, result) = state
            .hash_n_degree(fixture.root, seed, &footprints, &mut memory)
            .unwrap();
        let expected_order: Vec<_> = std::iter::once(fixture.root)
            .chain(fixture.branches)
            .chain(fixture.tails)
            .collect();
        assert_eq!(
            result.order(),
            expected_order,
            "the first equal candidate retains its complete issuance order"
        );
        result.release(&mut memory).unwrap();
        state.release_incidence(footprints, &mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    /// Cancellation after charged source initialization interrupts new resident
    /// key work, without new reads/charges, and cannot prevent mandatory cleanup.
    #[test]
    fn resident_subsearch_cancellation_preserves_charges_reads_and_cleanup() {
        let fixture = memo_fixture();
        let signal = CanonStopAfter::new(usize::MAX);
        let run = SearchRun::new(SearchPolicy::Unlimited, Some(&signal));
        let mut state = CanonState::new(
            &fixture.view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let mut storage = rendering::ScratchGrant::new(crate::NoopReservation::default());
        let mut memory = Memory::new(&mut storage);
        let footprints = state.collect_incidence(&mut memory).unwrap();
        for &id in &state.blanks {
            let hash = first_degree_of(&state, id, &footprints).unwrap();
            state.first_degree.push(hash);
        }
        let mut entry = memo_entry(fixture.root, fixture.branches, &mut memory);
        let search_entry = memo_entry(fixture.root, fixture.branches, &mut memory);
        let (hash, completed) = state
            .hash_n_degree(fixture.branches[0], search_entry, &footprints, &mut memory)
            .unwrap();
        let mut memo = memo::Memo::new(&footprints).unwrap();
        memo.completed(
            &state,
            (fixture.branches[0], hash),
            &completed,
            entry.order().len(),
            &mut memory,
            |_| {},
        )
        .unwrap();
        state
            .n_degree_frame(
                fixture.branches[0],
                &entry,
                &footprints,
                &mut memory,
                || {
                    (
                        RdfcSearchContext::InitialFrame {
                            root_ordinal: state.blank_ordinal(fixture.branches[0]),
                        },
                        RdfcActivePath::UnbuiltRoot,
                        None,
                    )
                },
            )
            .unwrap();
        let reads = fixture.view.reads.get();
        let work = run.work();
        signal.0.store(3, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            memo.lookup(&state, fixture.branches[0], &mut entry, &mut memory, |_| {},),
            Err(CanonError::Stopped)
        ));
        assert_eq!(fixture.view.reads.get(), reads);
        assert_eq!(run.work(), work);
        memo.release(&mut memory).unwrap();
        completed.release(&mut memory).unwrap();
        entry.release(&mut memory).unwrap();
        state.release_incidence(footprints, &mut memory).unwrap();
        assert_eq!(
            memory.admitted_bytes(),
            0,
            "a latched stop must not skip destruction/refunds"
        );
    }

    /// Empty issuance retains the original reserved-vocabulary reservation only.
    #[test]
    fn empty_issuance_does_not_acquire_a_footprint_reservation() {
        let view = FlatProbeView::observed(RdfDatasetBuilder::new().freeze().unwrap());
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        CanonState::new(
            &view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        )
        .with_issued_labels(|_, _| Ok(()))
        .unwrap();
        assert_eq!(view.reservations.get(), 1);
        assert_eq!(run.work().total(), 0);
    }

    /// A nested term can refuse its own cleanup after the provider has refused
    /// blank collection. The first cause must survive the nested admission.
    #[test]
    fn incidence_refusal_survives_nested_scratch_cleanup_refusal() {
        let mut builder = RdfDatasetBuilder::new();
        let s = iri(&mut builder, "subject");
        let p = iri(&mut builder, "predicate");
        let object = builder
            .intern_literal(RdfLiteral::typed("[_:inside]", purrdf_cdt::CDT_LIST))
            .unwrap();
        builder.push_quad(s, p, object, None).unwrap();
        let view = FlatProbeView::observed(builder.freeze().unwrap());
        let run = SearchRun::new(SearchPolicy::Unlimited, None);
        let mut state = CanonState::new(
            &view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let cause = FlatProbeFault("incidence scratch refusal");
        let result = rendering::ScratchGrant::deferred(|| {
            view.shrink_fault.set(ShrinkFault::Armed);
            Err::<crate::NoopReservation<FlatProbeFault>, _>(cause.clone())
        })
        .run(|memory| {
            let footprints = state.collect_incidence(memory)?;
            state
                .release_incidence(footprints, memory)
                .map_err(CanonError::Storage)
        });
        assert_eq!(view.shrink_fault.get(), ShrinkFault::Observed);
        assert_eq!(result, Err(CanonError::Read(cause)));
        assert_eq!(state.blanks, [] as [TermId; 0]);

        view.shrink_fault.set(ShrinkFault::Disabled);
        state
            .with_issued_labels(|state, _| {
                assert_eq!(state.canonical.issued.len(), 1);
                assert_eq!(state.run.work().total(), 0);
                Ok(())
            })
            .expect("the same source with scratch");
    }

    /// A failed inventory admission inside a composite term stays attributed
    /// to the search grant when the composite's own cleanup also refuses.
    #[test]
    fn related_inventory_refusal_survives_nested_scratch_cleanup_refusal() {
        let mut builder = RdfDatasetBuilder::new();
        let focus = builder.intern_blank("focus", BlankScope::DEFAULT).unwrap();
        let inside = builder.intern_blank("inside", BlankScope::DEFAULT).unwrap();
        let predicate = iri(&mut builder, "predicate");
        let object = builder
            .intern_literal(RdfLiteral::typed("[_:inside]", purrdf_cdt::CDT_LIST))
            .unwrap();
        builder.push_quad(focus, predicate, object, None).unwrap();
        let view = FlatProbeView::observed(builder.freeze().unwrap());
        let mut run = SearchRun::new(SearchPolicy::Unlimited, None);
        run.admit = run.admit.with_related_inventory();
        let mut state = CanonState::new(
            &view,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        );
        let mut storage =
            rendering::ScratchGrant::new(crate::NoopReservation::<FlatProbeFault>::default());
        let mut memory = Memory::new(&mut storage);
        let footprints = state.collect_incidence(&mut memory).unwrap();
        let mut issuer = IdIssuer::new(TEMP_PREFIX, false);
        issuer.issue(inside, &mut memory).unwrap();
        let cause = FlatProbeFault("related inventory scratch refusal");
        let result = rendering::ScratchGrant::deferred(|| {
            view.shrink_fault.set(ShrinkFault::Armed);
            Err::<crate::NoopReservation<FlatProbeFault>, _>(cause.clone())
        })
        .run(|memory| {
            state.n_degree_relations(focus, &issuer, &footprints, memory)?;
            Ok(())
        });
        assert_eq!(view.shrink_fault.get(), ShrinkFault::Observed);
        assert_eq!(result, Err(CanonError::Read(cause)));

        view.shrink_fault.set(ShrinkFault::Disabled);
        let mut groups = state
            .n_degree_relations(focus, &issuer, &footprints, &mut memory)
            .unwrap();
        let (_, occurrences) = groups.next().unwrap();
        assert_eq!(occurrences, [inside]);
        assert!(groups.next().is_none());
        memory.release_vec(occurrences).unwrap();
        groups.release(&mut memory).unwrap();
        issuer.release(&mut memory).unwrap();
        state.release_incidence(footprints, &mut memory).unwrap();
    }

    /// Label completion is not permission to return a truncated canonical document.
    #[test]
    fn controlled_canonicalization_unwinds_during_rdf12_output() {
        let dataset = statement_layer_fixture(Spelling::Native);
        let signal = CanonStopAfter::new(usize::MAX);
        let run = SearchRun::new(SearchPolicy::Unlimited, Some(&signal));
        CanonState::new(
            &*dataset,
            CanonScope::Dataset,
            CanonPresentation::Overlay,
            CanonHash::Sha256,
            &run,
        )
        .with_issued_labels(|state, _| {
            signal.0.store(8, std::sync::atomic::Ordering::Relaxed);
            let mut sink =
                result::ResultBuilder::new(&*dataset, CanonPresentation::Overlay).unwrap();
            assert!(matches!(
                state.emit_canonical_lines(
                    &mut Memory::new(&mut purrdf_lex::allocation::Resident),
                    &mut sink
                ),
                Err(CanonError::Stopped)
            ));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn view_pack_failures_keep_original_read_causes_and_checkpoint_fields() {
        use crate::ir::pack::PackBuilder;
        use purrdf_testkit::error_capture::Capture;

        let source = presentation_fixture();
        for (view, checkpoint) in [
            (
                FlatProbeView::already_failed(source.clone()),
                "pack-before-rows",
            ),
            (
                FlatProbeView::faults_on_first_read(source.clone()),
                "pack-after-rows",
            ),
        ] {
            let error = PackBuilder::build_view_bytes(
                &view,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None),
            )
            .unwrap_err();
            drop(view);
            let captured = Capture::read(&error);
            assert_eq!(captured.code, "pack-view-not-ready");
            assert_eq!(captured.child("checkpoint").code, checkpoint);
            let cause = captured.child("cause");
            assert_eq!(cause.code, "term-lookup-read");
            let original = cause.child("cause");
            assert_eq!(original.code, "flat-probe-fault");
            assert!(matches!(
                original.field("message"),
                purrdf_hash::error::ErrorValue::Message("the flat probe view faulted")
            ));
            let native = std::error::Error::source(&error)
                .and_then(std::error::Error::source)
                .and_then(|cause| cause.downcast_ref::<FlatProbeFault>())
                .unwrap();
            assert_eq!(native.0, "the flat probe view faulted");
        }
        assert_eq!(
            PackBuilder::build_view_bytes(
                &*source,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap(),
            PackBuilder::build_bytes(
                &source,
                &mut CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
            )
            .unwrap()
        );
    }

    /// The controlled entry point retains the backing view failure channel.
    #[test]
    fn controlled_canonicalization_preserves_read_failures() {
        let view = FlatProbeView::faults_on_first_read(presentation_fixture());
        let error = try_canonicalize_view(
            &view,
            CanonHash::Sha256,
            &mut CanonicalizationControl::new(
                RDFC_V2_CORPUS_POLICY,
                Some(&CanonStopAfter::new(usize::MAX)),
            ),
        )
        .unwrap_err();
        let CanonError::Read(cause) = &error else {
            panic!("the source fault takes precedence over provisional algorithm output");
        };
        let captured = purrdf_testkit::error_capture::Capture::read(&error);
        assert_eq!(captured.code, "canonical-read");
        let captured_cause = captured.child("cause");
        assert_eq!(captured_cause.code, "flat-probe-fault");
        assert!(matches!(
            captured_cause.field("message"),
            purrdf_hash::error::ErrorValue::Message("the flat probe view faulted")
        ));
        assert_eq!(
            std::error::Error::source(&error)
                .unwrap()
                .downcast_ref::<FlatProbeFault>(),
            Some(cause)
        );
    }
}
