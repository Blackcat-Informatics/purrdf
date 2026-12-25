// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The machine-readable RDF↔GTS loss ledger (C0).
//!
//! "RDF 1.2 fidelity" cannot be claimed for a conversion until either the GTS
//! representation is extended to carry every RDF 1.2 feature, **or** every
//! intentional loss is enumerated, tested, and exposed as a stable contract. This
//! module is option (b): a small, deterministic ledger of the known, accepted
//! conversion losses between the RDF 1.2 dataset IR and the GTS transport. The
//! gate is simple — `RdfBundle` fidelity is asserted **only** where the relevant
//! ledger [`LossLedger::is_empty`].
//!
//! The ledger is kernel-clean (PyO3-free) and renders to byte-stable JSON sorted
//! by code; the RDF↔GTS-only matrix ([`rdf_gts_loss_matrix_json`]) is committed at
//! `generated/rdf-loss-matrix.json` and the full enumerable registry
//! ([`loss_matrix_json`]) at `generated/transcode-loss-matrix.json`, each with a
//! drift gate in this module's tests that re-derives and compares it.
//!
//! [`LossEntry`]/[`LossLedger`] serve two disciplines (see [`LossLedger::contract`]
//! and [`LossLedger::record`]): a compile-time **contract** (the static ledgers
//! and the transcode matrix in this module) and a runtime **record** (an actual
//! conversion accumulating located losses as it runs). [`registered_pairs`] and
//! [`profile_for`] enumerate the closed set of `(from, to)` pairs and loss codes
//! known across BOTH disciplines, including the non-syntax `shacl`→`json-schema`
//! shapes projection, the `json-schema`→`pydantic-v2` code-generation profile,
//! the `json-schema`→`linkml-1.11` schema projection,
//! the `json-schema`→`typescript-7.0` declaration projection,
//! the `json-schema`→`graphql-september-2025` type-system projection,
//! all five fixed schema-language→`shacl` interpretation profiles,
//! the bidirectional RDF 1.2 dataset↔OKF profile, the bidirectional RDF↔LPG
//! semantic lowering, and the OBO Graphs/SKOS views;
//! [`loss_matrix_json`] renders that same enumerable registry.
//!
//! Callers extend [`LossProfile::builtin`] with their own [`LossDefinition`]
//! rows and pass the resulting profile explicitly to [`check_ledger_sound_in`]
//! and [`LossLedger::render_json_in`]. Custom meanings never mutate the builtin
//! registry or another caller's profile.

use std::borrow::Cow;
use std::collections::BTreeSet;

use purrdf_iri::json_escape::{JsonEscapes, push_body};

mod completeness;
pub mod conversion;
mod mismatch;
mod occurrence;
pub use mismatch::LossDifference;
mod profile;
pub use completeness::LossCompletenessError;
pub use occurrence::{
    LossDetail, LossGraphName, LossPathStep, LossPointerError, LossSite, LossSubject, LossTerm,
    LossValue,
};
pub use profile::{LossDefinition, LossProfile, LossProfileError, LossSoundnessError};

/// In-band machine code: a `CONSTRUCT` whose `WHERE` bound an RDF-1.2 reifier (via
/// an `rdf:reifies` triple pattern) but whose template drops that reifier — the
/// reification layer is lost at the projection. Declared in-band on the output
/// graph (a caller-configured `ProjectionLoss` node), NOT in this compile-time ledger.
pub const LOSS_REIFIER_LAYER_DROPPED: &str = "reifier-layer-dropped";

/// In-band machine code: a dropped reifier (see [`LOSS_REIFIER_LAYER_DROPPED`])
/// that ALSO carried annotation triples in the `WHERE` — those annotations are lost
/// too. Emitted in addition to the reifier-layer code, never alone.
pub const LOSS_ANNOTATION_LAYER_DROPPED: &str = "annotation-layer-dropped";

/// In-band machine code: a dropped, annotated reifier (see
/// [`LOSS_ANNOTATION_LAYER_DROPPED`]) where one of the dropped annotation
/// predicates was the caller-configured standpoint `accordingTo` predicate — the
/// standpoint scope is lost. Emitted in addition to the annotation-layer code, never alone.
pub const LOSS_STANDPOINT_SCOPE_DROPPED: &str = "standpoint-scope-dropped";

/// Runtime (`record`-discipline) code: a named graph the source dataset declares
/// without giving it any row was dropped, because the target syntax has no spelling
/// for an EMPTY named graph — N-Quads and HexTuples name a graph only on a row, and a
/// single-graph syntax has no graph construct at all. One entry is recorded per
/// dropped graph, naming it; a dataset with no declaration-only graph records none.
///
/// Not a static contract entry: the contract half of a ledger fires for every
/// conversion of a pair, and this loss exists only for datasets that declare an
/// empty graph. It is nonetheless REGISTERED — [`profile_for`] lists it for every
/// syntax pair whose source can write an empty graph and whose target cannot — so a
/// recorded entry renders `"intentional": true`. The realized source is
/// `purrdf_rdf::empty_named_graphs_dropped`.
pub const LOSS_EMPTY_NAMED_GRAPH_DROPPED: &str = "empty-named-graph-dropped";

/// Fixed schema-language carriers that the shapes engine can interpret as
/// SHACL. Order is canonical and used by the enumerable loss registry.
pub const SCHEMA_IMPORT_CODECS: &[&str] = &[
    "json-schema",
    "linkml-1.11",
    "pydantic-v2",
    "typescript-7.0",
    "graphql-september-2025",
];

/// One enumerated conversion loss between two representations.
///
/// Two construction disciplines share this type:
///
/// - **contract** (compile-time): built via [`LossLedger::contract`] from
///   `&'static str` literals wrapped in [`Cow::Borrowed`] — zero-alloc. Every
///   `code` in a contract ledger is unique (a duplicate panics at
///   construction); this is the reviewed, stable promise rendered into the
///   committed `generated/rdf-loss-matrix.json` / `generated/transcode-loss-matrix.json`
///   artifacts.
/// - **record** (runtime): built via [`LossLedger::record`] while an actual
///   conversion runs, using owned (`Cow::Owned`) strings. Duplicates are
///   expected — the same code can fire many times over one input — and each
///   entry MAY carry a [`site`](Self::site) and [`subject`](Self::subject) pinpointing where the loss
///   occurred.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LossEntry {
    /// Stable machine code, kebab-case (e.g. `direction-dropped`).
    pub code: Cow<'static, str>,
    /// Source representation (e.g. `"rdf-1.2-dataset"`).
    pub from: Cow<'static, str>,
    /// Target representation (e.g. `"gts"`).
    pub to: Cow<'static, str>,
    /// Human-readable explanation of what is dropped and why.
    pub note: Cow<'static, str>,
    /// Where the loss occurred. [`LossSite::Unspecified`] for every contract entry.
    pub site: LossSite,
    /// What the loss concerns. [`LossSubject::Absent`] for every contract entry.
    pub subject: LossSubject,
    /// Typed counts, identifiers and terms qualifying this occurrence, in the
    /// order the producer recorded them. Empty for every contract entry.
    pub detail: Vec<LossDetail>,
}

impl purrdf_hash::error::StructuredError for LossEntry {
    purrdf_hash::error_visit! {
        @record self { code, from, to, note, site, subject, detail } => "loss-entry" {
            "code" => Code(self.code.as_ref()),
            "from" => Code(self.from.as_ref()),
            "to" => Code(self.to.as_ref()),
            "note" => Text(self.note.as_ref()),
            "site" => Record(&self.site),
            "subject" => Record(&self.subject),
            "detail" => List(self.detail.iter().map(|detail| purrdf_hash::error::ErrorValue::Record(detail))),
        }
    }
}

impl LossEntry {
    /// The occurrence data as one human-readable line. Presentation only: the
    /// typed members are the stored and serialized form.
    #[must_use]
    pub fn presentation(&self) -> String {
        let mut out = String::from(self.note.as_ref());
        let mut part = String::new();
        self.site.present(&mut part);
        if !part.is_empty() {
            out.push_str(" (");
            out.push_str(&part);
            part.clear();
            self.subject.present(&mut part);
            if !part.is_empty() {
                out.push_str(", ");
                out.push_str(&part);
            }
            out.push(')');
        } else {
            self.subject.present(&mut part);
            if !part.is_empty() {
                out.push_str(" (");
                out.push_str(&part);
                out.push(')');
            }
        }
        for detail in &self.detail {
            out.push_str("; ");
            detail.present(&mut out);
        }
        out
    }
}

/// An ordered, deterministic set of [`LossEntry`] for one conversion direction
/// (or the combined matrix).
///
/// Entries are kept sorted by `code` so every render is byte-identical regardless
/// of construction order. Codes are unique within a ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossLedger {
    entries: Vec<LossEntry>,
}

purrdf_hash::default_from_new!(LossLedger);

impl LossLedger {
    /// An empty **runtime** ledger, ready to accumulate losses via
    /// [`Self::record`] as a conversion proceeds.
    ///
    /// `const`, so an empty ledger can initialise a `const` or `static` and sit in a
    /// struct literal evaluated at compile time; [`Default`] delegates here.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Build a **contract** ledger from static entries, sorting by `code` for
    /// determinism.
    ///
    /// Panics on a duplicate `code`: a contract ledger is a compiled-in
    /// promise and a collision is a programming error (hard-fail, per the
    /// no-optionality doctrine), not a runtime condition to tolerate.
    pub fn contract(mut entries: Vec<LossEntry>) -> Self {
        entries.sort_by(|a, b| a.code.cmp(&b.code));
        for pair in entries.windows(2) {
            assert_ne!(
                pair[0].code, pair[1].code,
                "duplicate loss code `{}` in ledger",
                pair[0].code
            );
        }
        Self { entries }
    }

    /// Append a runtime loss entry.
    ///
    /// Unlike [`Self::contract`], duplicates are expected (the same code can
    /// fire many times over one input) and are never rejected; ordering for
    /// [`Self::render_json`] is computed at render time, not at insertion.
    pub fn record(&mut self, entry: LossEntry) {
        self.entries.push(entry);
    }

    /// Append a runtime loss through the caller's storage admission.
    ///
    /// The entry's owned fields must already belong to this memory or an
    /// independent owner. Existing entries preserve their insertion order.
    ///
    /// # Errors
    /// Returns the original storage refusal before changing the ledger.
    pub fn record_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &mut self,
        entry: LossEntry,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        memory.push(&mut self.entries, entry)
    }

    /// Move actual runtime losses into this ledger without relabeling fields.
    /// Admission completes before either ledger's entries are appended.
    pub fn append_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &mut self,
        other: Self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        memory.reserve(&mut self.entries, other.entries.len())?;
        self.entries.extend(other.entries);
        Ok(())
    }

    /// The ledger entries.
    ///
    /// For a [`Self::contract`] ledger this is sorted by `code` (the
    /// construction-time order). For a [`Self::record`]-built ledger this is
    /// insertion order; use [`Self::render_json`] for the canonical
    /// `(from, to, code, site, subject, detail)` sort.
    pub fn entries(&self) -> &[LossEntry] {
        &self.entries
    }

    /// `true` when no losses are recorded. Fidelity is asserted only here.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Render the ledger as deterministic, versioned JSON: a top-level object
    /// `{ "schema_version": 2, "losses": [ ... ] }`, entries sorted by
    /// `(from, to, code, site, subject, detail)`, 2-space indented, with a
    /// trailing newline. Each entry carries typed `site`, `subject` and
    /// `detail` members.
    ///
    /// This is the stable public runtime-ledger schema downstream consumers
    /// (e.g. a `--loss-ledger` CLI flag) pin against; `schema_version` bumps
    /// only on a breaking shape change. The static contract renders
    /// ([`rdf_gts_loss_matrix_json`], [`loss_matrix_json`]) keep the bare
    /// JSON-array shape instead (no `schema_version`), so the committed
    /// `generated/*.json` matrix artifacts stay unchanged.
    pub fn render_json(&self) -> String {
        self.render_json_in(&LossProfile::builtin())
    }

    /// Render using the caller's explicit profile to judge each entry's intent.
    /// Ordering and schema are identical to [`Self::render_json`]; occurrence
    /// notes and locations are retained independently of code descriptions.
    pub fn render_json_in(&self, profile: &LossProfile) -> String {
        let mut sorted = self.entries.clone();
        sorted.sort_by(LossEntry::canonical_cmp);
        render_versioned(&sorted, profile)
    }
}

/// The intentional losses incurred projecting the RDF 1.2 dataset IR → GTS.
pub fn rdf_to_gts_loss_ledger() -> LossLedger {
    contract_profile("rdf-1.2-dataset", "gts", RDF_TO_GTS_PROFILE)
}

/// The intentional losses incurred reading GTS → the RDF 1.2 dataset IR.
pub fn gts_to_rdf_loss_ledger() -> LossLedger {
    contract_profile("gts", "rdf-1.2-dataset", GTS_TO_RDF_PROFILE)
}

/// The closed loss contract for projecting an arbitrary RDF 1.2 dataset to an
/// OKF Markdown bundle.
///
/// OKF is a deliberately narrow authoring profile. Profile quads in the default
/// graph and its derived Markdown-link statement layer are representable; named
/// graph placement, other RDF/OWL statements, and unrelated RDF 1.2
/// reifier/annotation rows are not. The native OKF writer records only the codes
/// that occur for the dataset being written, while this contract enumerates every
/// code it is permitted to record.
pub fn rdf_to_okf_loss_ledger() -> LossLedger {
    contract_profile("rdf-1.2-dataset", "okf", RDF_TO_OKF_PROFILE)
}

/// The closed loss contract for lifting an OKF Markdown bundle into an RDF 1.2
/// event stream.
///
/// Frontmatter-less `index.md` files are navigation-only pages: their body is not
/// attached to an OKF concept and therefore does not enter the RDF profile. The
/// reader records each skipped page with this code and a file location.
pub fn okf_to_rdf_loss_ledger() -> LossLedger {
    contract_profile("okf", "rdf-1.2-dataset", OKF_TO_RDF_PROFILE)
}

const RDF_TO_GTS_PROFILE: &[(&str, &str)] = &[(
    "blob-bytes-absent",
    "Blob payloads are preserved as content-addressed references (the blob_id digest \
     plus the origin file id), never materialized into the RDF IR, which must stay \
     value-light for arbitrarily large payloads (e.g. multi-terabyte data dumps). A \
     destination GTS carries the reference; the payload bytes are streamed \
     origin->destination on demand (deferred materialization).",
)];

/// Closed loss profile for explicit GTS inline-payload admission to columnar v1.
/// This describes blob admission only, not the GTS envelope as a whole.
pub fn gts_to_columnar_loss_ledger() -> LossLedger {
    contract_profile(
        "gts",
        "columnar-v1",
        &[
            (
                "blob-byte-budget",
                "An inline blob occurrence was not admitted under the caller's explicit byte ceilings; an unverified digest remains a container claim.",
            ),
            (
                "blob-metadata-budget",
                "An inline blob occurrence was not admitted under the caller's explicit public-metadata ceiling.",
            ),
            (
                "blob-capability-unavailable",
                "An inline blob occurrence could not be decoded because a recognized codec, key or decryptor capability is unavailable.",
            ),
            (
                "blob-inline-payload-unavailable",
                "A declared blob reference had no admitted inline payload at the end of the source.",
            ),
        ],
    )
}

const GTS_TO_RDF_PROFILE: &[(&str, &str)] = &[
    (
        "bnode-scope-flatten",
        "`purrdf_gts::reader::read()` folds all segments into one term table, collapsing \
         per-segment blank-node scope; the distinct scopes are recovered only via the \
         streaming-event importer.",
    ),
    (
        "language-tag-case-folded",
        "A GTS file compares a language tag bytewise; a dataset holds the tag folded to \
         ASCII lower case, so a tag that is not already lower case loses its written \
         spelling and two terms that differ only in tag case become one.",
    ),
];

const RDF_TO_OKF_PROFILE: &[(&str, &str)] = &[
    (
        "named-graph-dropped",
        "OKF documents have no named-graph placement; a quad asserted outside the \
         default graph cannot be represented in Markdown frontmatter or body text.",
    ),
    (
        "okf-annotation-dropped",
        "An RDF 1.2 annotation outside the exact caller-configured OKF Markdown-link \
         profile has no OKF representation and is omitted from the bundle.",
    ),
    (
        "okf-non-profile-quad-dropped",
        "An RDF statement outside the caller-configured OKF profile, including an \
         OWL axiom, has no Markdown/frontmatter field and is omitted from the bundle.",
    ),
    (
        "okf-reifier-dropped",
        "An RDF 1.2 reifier outside the exact caller-configured OKF Markdown-link \
         profile has no OKF representation and is omitted from the bundle.",
    ),
];

const OKF_TO_RDF_PROFILE: &[(&str, &str)] = &[(
    "okf-navigation-page-dropped",
    "A frontmatter-less index.md navigation page has no OKF concept subject and is \
     omitted from the RDF profile; its path is recorded on the runtime loss entry.",
)];

/// RDF→LPG loss code: an RDF predicate/object statement becomes a native property
/// graph edge or property whose target data model has no RDF model-theoretic meaning.
pub const LOSS_LPG_EDGE_SEMANTICS_LOWERED: &str = "lpg-edge-semantics-lowered";
/// RDF→LPG loss code: `rdf:type` becomes an LPG label.
pub const LOSS_LPG_TYPE_SEMANTICS_LOWERED: &str = "lpg-type-semantics-lowered";
/// RDF→LPG loss code: an RDF literal becomes an LPG property value.
pub const LOSS_LPG_LITERAL_SEMANTICS_LOWERED: &str = "lpg-literal-semantics-lowered";
/// RDF→LPG loss code: blank-node identity/scope moves to RDF sideband.
pub const LOSS_LPG_BLANK_SCOPE_SIDEBAND: &str = "lpg-blank-scope-sideband";
/// RDF→LPG loss code: named-graph placement moves to RDF sideband.
pub const LOSS_LPG_NAMED_GRAPH_SIDEBAND: &str = "lpg-named-graph-sideband";
/// RDF→LPG loss code: an RDF 1.2 triple term moves to structural sideband.
pub const LOSS_LPG_TRIPLE_TERM_SIDEBAND: &str = "lpg-triple-term-sideband";
/// RDF→LPG loss code: an RDF 1.2 reifier binding moves to structural sideband.
pub const LOSS_LPG_REIFIER_SIDEBAND: &str = "lpg-reifier-sideband";
/// RDF→LPG loss code: an RDF 1.2 annotation moves to structural sideband.
pub const LOSS_LPG_ANNOTATION_SIDEBAND: &str = "lpg-annotation-sideband";

/// LPG→RDF loss code: a native node identifier is interpreted under caller policy.
pub const LOSS_LPG_NODE_ID_INTERPRETED: &str = "lpg-node-id-interpreted";
/// LPG→RDF loss code: a native LPG label is interpreted as an RDF class.
pub const LOSS_LPG_LABEL_INTERPRETED: &str = "lpg-label-interpreted";
/// LPG→RDF loss code: a native edge type is interpreted as an RDF predicate.
pub const LOSS_LPG_EDGE_TYPE_INTERPRETED: &str = "lpg-edge-type-interpreted";
/// LPG→RDF loss code: a native property key is interpreted as an RDF predicate.
pub const LOSS_LPG_PROPERTY_KEY_INTERPRETED: &str = "lpg-property-key-interpreted";
/// LPG→RDF loss code: a native scalar/list value is interpreted as an RDF term.
pub const LOSS_LPG_VALUE_INTERPRETED: &str = "lpg-value-interpreted";
/// LPG→RDF loss code: native edge identity has no RDF statement identity by itself.
pub const LOSS_LPG_EDGE_ID_DROPPED: &str = "lpg-edge-id-dropped";

/// RDF→OBO Graphs loss code: named-graph placement is absent from OBO Graphs.
pub const LOSS_OBO_NAMED_GRAPH_DROPPED: &str = "obo-named-graph-dropped";
/// RDF→OBO Graphs loss code: a statement outside the configured OBO/OWL profile is omitted.
pub const LOSS_OBO_NON_PROFILE_STATEMENT_DROPPED: &str = "obo-non-profile-statement-dropped";
/// RDF→OBO Graphs loss code: blank-node identity cannot be retained as a stable OBO id.
pub const LOSS_OBO_BLANK_IDENTITY_DROPPED: &str = "obo-blank-identity-dropped";
/// RDF→OBO Graphs loss code: a literal facet exceeds the OBO Graphs scalar surface.
pub const LOSS_OBO_LITERAL_FIDELITY_WIDENED: &str = "obo-literal-fidelity-widened";
/// RDF→OBO Graphs loss code: an RDF 1.2 triple term has no OBO Graphs term slot.
pub const LOSS_OBO_TRIPLE_TERM_DROPPED: &str = "obo-triple-term-dropped";
/// RDF→OBO Graphs loss code: a reifier binding is not retained.
pub const LOSS_OBO_REIFIER_DROPPED: &str = "obo-reifier-dropped";
/// RDF→OBO Graphs loss code: a statement annotation is not retained.
pub const LOSS_OBO_ANNOTATION_DROPPED: &str = "obo-annotation-dropped";

/// RDF→SKOS loss code: named-graph placement is absent from the selected SKOS view.
pub const LOSS_SKOS_NAMED_GRAPH_DROPPED: &str = "skos-named-graph-dropped";
/// RDF→SKOS loss code: a statement outside the configured concept profile is omitted.
pub const LOSS_SKOS_NON_PROFILE_STATEMENT_DROPPED: &str = "skos-non-profile-statement-dropped";
/// RDF→SKOS loss code: a blank-node resource lacks stable concept identity.
pub const LOSS_SKOS_BLANK_IDENTITY_DROPPED: &str = "skos-blank-identity-dropped";
/// RDF→SKOS loss code: an RDF 1.2 triple term is outside the concept view.
pub const LOSS_SKOS_TRIPLE_TERM_DROPPED: &str = "skos-triple-term-dropped";
/// RDF→SKOS loss code: a reifier binding is outside the concept view.
pub const LOSS_SKOS_REIFIER_DROPPED: &str = "skos-reifier-dropped";
/// RDF→SKOS loss code: a statement annotation is outside the concept view.
pub const LOSS_SKOS_ANNOTATION_DROPPED: &str = "skos-annotation-dropped";

/// RDF→curated CSVW loss code: a source graph is outside caller scope.
pub const LOSS_CSVW_TERMS_GRAPH_UNSELECTED: &str = "csvw-terms-graph-unselected";
/// RDF→curated CSVW loss code: an explicitly empty named graph has no table row.
pub const LOSS_CSVW_TERMS_EMPTY_GRAPH_DROPPED: &str = "csvw-terms-empty-graph-dropped";
/// RDF→curated CSVW loss code: an RDF subject cannot be a stable IRI row identity.
pub const LOSS_CSVW_TERMS_SUBJECT_UNREPRESENTABLE: &str = "csvw-terms-subject-unrepresentable";
/// RDF→curated CSVW loss code: an IRI subject matches no declared table.
pub const LOSS_CSVW_TERMS_SUBJECT_UNSELECTED: &str = "csvw-terms-subject-unselected";
/// RDF→curated CSVW loss code: a selected subject's predicate has no declared column.
pub const LOSS_CSVW_TERMS_PREDICATE_UNMAPPED: &str = "csvw-terms-predicate-unmapped";
/// RDF→curated CSVW loss code: an object does not match its column's declared RDF facets.
pub const LOSS_CSVW_TERMS_OBJECT_UNREPRESENTABLE: &str = "csvw-terms-object-unrepresentable";
/// RDF→curated CSVW loss code: mapped content omits source named-graph placement.
pub const LOSS_CSVW_TERMS_NAMED_GRAPH_PLACEMENT_DROPPED: &str =
    "csvw-terms-named-graph-placement-dropped";
/// RDF→curated CSVW loss code: an RDF 1.2 reifier binding has no table slot.
pub const LOSS_CSVW_TERMS_REIFIER_DROPPED: &str = "csvw-terms-reifier-dropped";
/// RDF→curated CSVW loss code: an RDF 1.2 statement annotation has no table slot.
pub const LOSS_CSVW_TERMS_ANNOTATION_DROPPED: &str = "csvw-terms-annotation-dropped";

/// RDF→research-object loss code: source named-graph placement is not carried.
pub const LOSS_RESEARCH_NAMED_GRAPH_DROPPED: &str = "research-object-named-graph-dropped";
/// RDF→research-object loss code: an explicitly empty named graph is not carried.
pub const LOSS_RESEARCH_EMPTY_GRAPH_DROPPED: &str = "research-object-empty-graph-dropped";
/// RDF→research-object loss code: a blank identity is resolved under caller policy.
pub const LOSS_RESEARCH_BLANK_IDENTITY_RESOLVED: &str = "research-object-blank-identity-resolved";
/// RDF→research-object loss code: an RDF 1.2 triple term is not representable.
pub const LOSS_RESEARCH_TRIPLE_TERM_DROPPED: &str = "research-object-triple-term-dropped";
/// RDF→research-object loss code: a reifier binding is not representable.
pub const LOSS_RESEARCH_REIFIER_DROPPED: &str = "research-object-reifier-dropped";
/// RDF→research-object loss code: a statement annotation is not representable.
pub const LOSS_RESEARCH_ANNOTATION_DROPPED: &str = "research-object-annotation-dropped";
/// RDF→research-object loss code: a statement is outside caller-configured roles.
pub const LOSS_RESEARCH_UNMAPPED_STATEMENT_DROPPED: &str =
    "research-object-unmapped-statement-dropped";
/// RDF→research-object loss code: a literal facet is absent from the target profile.
pub const LOSS_RESEARCH_LITERAL_FIDELITY_DROPPED: &str = "research-object-literal-fidelity-dropped";
/// RDF→research-object loss code: a common pivot field is absent from the target profile.
pub const LOSS_RESEARCH_PROFILE_FIELD_DROPPED: &str = "research-object-profile-field-dropped";
/// Research-object→RDF loss code: an unrecognized native member is omitted.
pub const LOSS_RESEARCH_UNKNOWN_MEMBER_DROPPED: &str = "research-object-unknown-member-dropped";
/// Research-object→RDF loss code: a known but unsupported value shape is omitted.
pub const LOSS_RESEARCH_UNSUPPORTED_VALUE_DROPPED: &str =
    "research-object-unsupported-value-dropped";
/// Research-object→RDF loss code: inline payload bytes are outside metadata RDF.
pub const LOSS_RESEARCH_INLINE_PAYLOAD_DROPPED: &str = "research-object-inline-payload-dropped";
/// Research-object→RDF loss code: document order has no RDF semantic slot.
pub const LOSS_RESEARCH_ORDER_DROPPED: &str = "research-object-order-dropped";
/// Research-object→RDF loss code: a local identifier is resolved under caller policy.
pub const LOSS_RESEARCH_LOCAL_ID_RESOLVED: &str = "research-object-local-id-resolved";

/// Versioned research-object codec names governed by the shared semantic pivot.
pub const RESEARCH_OBJECT_CODECS: &[&str] = &[
    "croissant-1.1",
    "ro-crate-1.3",
    "datacite-4.6",
    "dcat-3",
    "frictionless-data-package-1",
];

const RDF_LPG_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_LPG_ANNOTATION_SIDEBAND,
        "An RDF 1.2 statement annotation has no native property-graph semantics. Its exact term, \
         predicate, object, and graph remain in the canonical RDF sideband for reversal.",
    ),
    (
        LOSS_LPG_BLANK_SCOPE_SIDEBAND,
        "A blank node's RDF label scope has no native property-graph equivalent. Exact label and \
         scope remain in the canonical RDF identity sideband.",
    ),
    (
        LOSS_LPG_EDGE_SEMANTICS_LOWERED,
        "An RDF predicate/object statement is lowered to an LPG edge or property. Full RDF term \
         identity remains in sideband, but an LPG consumer does not inherit RDF semantics.",
    ),
    (
        LOSS_LPG_LITERAL_SEMANTICS_LOWERED,
        "An RDF literal is lowered to an LPG property value. Lexical form, datatype, language, and \
         RDF 1.2 base direction remain in sideband for exact reversal.",
    ),
    (
        LOSS_LPG_NAMED_GRAPH_SIDEBAND,
        "Property graphs have no RDF named-graph slot. Exact graph placement remains in sideband \
         but is invisible to native LPG graph semantics.",
    ),
    (
        LOSS_LPG_REIFIER_SIDEBAND,
        "An RDF 1.2 reifier binding has no native property-graph construct. It remains in canonical \
         structural sideband for exact reversal.",
    ),
    (
        LOSS_LPG_TRIPLE_TERM_SIDEBAND,
        "An RDF 1.2 quoted triple term has no native LPG scalar or node kind. Its recursive RDF \
         value remains in canonical structural sideband.",
    ),
    (
        LOSS_LPG_TYPE_SEMANTICS_LOWERED,
        "An rdf:type statement is lowered to an LPG label under caller-supplied vocabulary. Exact \
         RDF identity remains in sideband, while native label semantics are implementation-defined.",
    ),
];

const LPG_RDF_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_LPG_EDGE_ID_DROPPED,
        "A native LPG edge id has no RDF statement identity unless caller configuration maps it to \
         a reifier; an unmapped edge id is omitted while the edge statement is retained.",
    ),
    (
        LOSS_LPG_EDGE_TYPE_INTERPRETED,
        "A native LPG edge type is interpreted as an RDF predicate under mandatory caller mapping.",
    ),
    (
        LOSS_LPG_LABEL_INTERPRETED,
        "A native LPG label is interpreted as an RDF class under mandatory caller mapping.",
    ),
    (
        LOSS_LPG_NODE_ID_INTERPRETED,
        "A native LPG node id without canonical RDF identity sideband is interpreted as an RDF IRI \
         or blank node under mandatory caller policy.",
    ),
    (
        LOSS_LPG_PROPERTY_KEY_INTERPRETED,
        "A native LPG property key is interpreted as an RDF predicate under mandatory caller mapping.",
    ),
    (
        LOSS_LPG_VALUE_INTERPRETED,
        "A native LPG scalar or list without canonical RDF term sideband is interpreted as one or \
         more RDF terms under mandatory caller policy.",
    ),
];

const RDF_OBO_GRAPHS_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_OBO_ANNOTATION_DROPPED,
        "An RDF 1.2 statement annotation outside an exact configured OBO metadata slot has no OBO \
         Graphs representation and is omitted.",
    ),
    (
        LOSS_OBO_BLANK_IDENTITY_DROPPED,
        "A blank-node resource has no stable OBO node id; profile statements rooted at that blank \
         node are omitted rather than assigned a fabricated IRI.",
    ),
    (
        LOSS_OBO_LITERAL_FIDELITY_WIDENED,
        "An RDF literal facet not carried by the selected OBO Graphs scalar field is widened to the \
         representable lexical value, with the source location recorded.",
    ),
    (
        LOSS_OBO_NAMED_GRAPH_DROPPED,
        "OBO Graphs 0.3.2 has no RDF named-graph placement; the selected graph content may remain \
         while its graph-name slot is omitted.",
    ),
    (
        LOSS_OBO_NON_PROFILE_STATEMENT_DROPPED,
        "An RDF statement outside the mandatory caller-configured OBO/OWL role profile has no OBO \
         Graphs object and is omitted.",
    ),
    (
        LOSS_OBO_REIFIER_DROPPED,
        "An RDF 1.2 reifier binding outside an exact OBO axiom-metadata mapping has no OBO Graphs \
         representation and is omitted.",
    ),
    (
        LOSS_OBO_TRIPLE_TERM_DROPPED,
        "An RDF 1.2 quoted triple term has no OBO Graphs 0.3.2 term kind and is omitted from the view.",
    ),
];

const RDF_SKOS_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_SKOS_ANNOTATION_DROPPED,
        "An RDF 1.2 statement annotation has no configured SKOS concept-view role and is omitted.",
    ),
    (
        LOSS_SKOS_BLANK_IDENTITY_DROPPED,
        "A blank-node resource cannot serve as a stable concept identity under the configured SKOS \
         view and is omitted rather than assigned a fabricated IRI.",
    ),
    (
        LOSS_SKOS_NAMED_GRAPH_DROPPED,
        "The selected SKOS concept-scheme view does not carry source named-graph placement; the \
         mapped statement may remain while its graph-name slot is omitted.",
    ),
    (
        LOSS_SKOS_NON_PROFILE_STATEMENT_DROPPED,
        "An RDF statement outside the caller-configured SKOS concept, label, hierarchy, note, \
         mapping, membership, and top-concept roles is omitted from the view.",
    ),
    (
        LOSS_SKOS_REIFIER_DROPPED,
        "An RDF 1.2 reifier binding has no configured SKOS concept-view role and is omitted.",
    ),
    (
        LOSS_SKOS_TRIPLE_TERM_DROPPED,
        "An RDF 1.2 quoted triple term is outside the SKOS concept-view term surface and is omitted.",
    ),
];

const RDF_CSVW_TERMS_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_CSVW_TERMS_ANNOTATION_DROPPED,
        "An RDF 1.2 statement annotation has no caller-declared curated CSVW column and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_EMPTY_GRAPH_DROPPED,
        "An explicitly empty named graph has no row or cell in a curated CSVW table and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_GRAPH_UNSELECTED,
        "A source quad belongs to a graph outside the caller's explicit curated-table graph scope and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_NAMED_GRAPH_PLACEMENT_DROPPED,
        "A represented statement came from a selected named graph; its subject, predicate, and object remain while named-graph placement is absent from the wide table.",
    ),
    (
        LOSS_CSVW_TERMS_OBJECT_UNREPRESENTABLE,
        "A mapped predicate's object does not match the column's caller-declared IRI or exact literal datatype/language/direction facets and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_PREDICATE_UNMAPPED,
        "A statement about a selected row subject uses no predicate column declared for that table and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_REIFIER_DROPPED,
        "An RDF 1.2 reifier binding has no row or cell in the caller-declared curated CSVW tables and is omitted.",
    ),
    (
        LOSS_CSVW_TERMS_SUBJECT_UNREPRESENTABLE,
        "A blank-node or quoted-triple subject cannot serve as an exact stable IRI row identity and is omitted rather than assigned a fabricated identity.",
    ),
    (
        LOSS_CSVW_TERMS_SUBJECT_UNSELECTED,
        "An IRI subject does not match any caller-declared table selector and its statements are omitted.",
    ),
];

const RDF_RESEARCH_OBJECT_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_RESEARCH_ANNOTATION_DROPPED,
        "An RDF 1.2 statement annotation has no native research-object metadata slot and is omitted.",
    ),
    (
        LOSS_RESEARCH_BLANK_IDENTITY_RESOLVED,
        "A blank-node entity identity is resolved to a deterministic data IRI under the caller-supplied entity base; blank scope is not carried by the native profile.",
    ),
    (
        LOSS_RESEARCH_EMPTY_GRAPH_DROPPED,
        "An explicitly empty named graph has no research-object metadata representation and is omitted.",
    ),
    (
        LOSS_RESEARCH_LITERAL_FIDELITY_DROPPED,
        "An RDF literal language, direction, or datatype facet absent from the selected native profile is omitted while its lexical value is retained.",
    ),
    (
        LOSS_RESEARCH_NAMED_GRAPH_DROPPED,
        "Research-object metadata profiles do not retain RDF named-graph placement; mapped statement content may remain in the native document.",
    ),
    (
        LOSS_RESEARCH_PROFILE_FIELD_DROPPED,
        "A field represented by the common research-object semantic pivot has no slot in the selected native profile and is omitted with its entity location recorded.",
    ),
    (
        LOSS_RESEARCH_REIFIER_DROPPED,
        "An RDF 1.2 reifier binding has no native research-object metadata construct and is omitted.",
    ),
    (
        LOSS_RESEARCH_TRIPLE_TERM_DROPPED,
        "An RDF 1.2 quoted triple term has no native research-object scalar or reference representation and is omitted.",
    ),
    (
        LOSS_RESEARCH_UNMAPPED_STATEMENT_DROPPED,
        "An RDF statement outside the complete caller-configured research-object role map is omitted from the native document.",
    ),
];

const RESEARCH_OBJECT_RDF_PROFILE: &[(&str, &str)] = &[
    (
        LOSS_RESEARCH_INLINE_PAYLOAD_DROPPED,
        "Inline resource payload bytes are outside the RDF metadata pivot and are omitted; only their described resource metadata is retained.",
    ),
    (
        LOSS_RESEARCH_LOCAL_ID_RESOLVED,
        "A profile-local entity identifier is resolved beneath the caller-supplied entity base; its original relative spelling remains in mapped path metadata where available.",
    ),
    (
        LOSS_RESEARCH_ORDER_DROPPED,
        "Native array or XML element order without declared semantic meaning has no RDF slot and is canonicalized into set order.",
    ),
    (
        LOSS_RESEARCH_UNKNOWN_MEMBER_DROPPED,
        "An unrecognized native JSON member or XML element is outside the closed research-object mapping and is omitted with its source location recorded.",
    ),
    (
        LOSS_RESEARCH_UNSUPPORTED_VALUE_DROPPED,
        "A recognized native member used a value shape outside the supported semantic mapping and is omitted with its source location recorded.",
    ),
];

fn contract_profile(
    from: &'static str,
    to: &'static str,
    profile: &'static [(&'static str, &'static str)],
) -> LossLedger {
    LossLedger::contract(
        profile
            .iter()
            .map(|&(code, note)| LossEntry {
                code: Cow::Borrowed(code),
                from: Cow::Borrowed(from),
                to: Cow::Borrowed(to),
                note: Cow::Borrowed(note),
                site: LossSite::Unspecified,
                subject: LossSubject::Absent,
                detail: Vec::new(),
            })
            .collect(),
    )
}

/// Closed RDF 1.2 dataset→canonical LPG semantic-lowering contract.
pub fn rdf_to_lpg_loss_ledger() -> LossLedger {
    contract_profile("rdf-1.2-dataset", "lpg", RDF_LPG_PROFILE)
}

/// Closed canonical/native LPG→RDF 1.2 interpretation contract.
pub fn lpg_to_rdf_loss_ledger() -> LossLedger {
    contract_profile("lpg", "rdf-1.2-dataset", LPG_RDF_PROFILE)
}

/// Closed RDF 1.2 dataset→OBO Graphs 0.3.2 view contract.
pub fn rdf_to_obo_graphs_loss_ledger() -> LossLedger {
    contract_profile(
        "rdf-1.2-dataset",
        "obo-graphs-0.3.2",
        RDF_OBO_GRAPHS_PROFILE,
    )
}

/// Closed RDF 1.2 dataset→SKOS concept-scheme view contract.
pub fn rdf_to_skos_loss_ledger() -> LossLedger {
    contract_profile("rdf-1.2-dataset", "skos", RDF_SKOS_PROFILE)
}

/// Closed RDF 1.2 dataset→caller-declared curated CSVW terms contract.
pub fn rdf_to_csvw_terms_loss_ledger() -> LossLedger {
    contract_profile("rdf-1.2-dataset", "csvw-terms", RDF_CSVW_TERMS_PROFILE)
}

/// Closed RDF 1.2 dataset→versioned research-object projection contract.
///
/// # Panics
///
/// Panics when `profile` is not one of [`RESEARCH_OBJECT_CODECS`]; callers use
/// closed profile enums, so an unknown value is a programming error.
pub fn rdf_to_research_object_loss_ledger(profile: &str) -> LossLedger {
    let profile = canonical_research_object_codec(profile);
    contract_profile("rdf-1.2-dataset", profile, RDF_RESEARCH_OBJECT_PROFILE)
}

/// Closed versioned research-object→RDF 1.2 interpretation contract.
///
/// # Panics
///
/// Panics when `profile` is not one of [`RESEARCH_OBJECT_CODECS`].
pub fn research_object_to_rdf_loss_ledger(profile: &str) -> LossLedger {
    let profile = canonical_research_object_codec(profile);
    contract_profile(profile, "rdf-1.2-dataset", RESEARCH_OBJECT_RDF_PROFILE)
}

/// Closed schema-language→SHACL interpretation contract.
///
/// # Panics
///
/// Panics when `source` is not one of [`SCHEMA_IMPORT_CODECS`]. Public import
/// APIs use fixed dialect identifiers, so an unknown value is a programming
/// error rather than a runtime fallback.
pub fn schema_to_shacl_loss_ledger(source: &str) -> LossLedger {
    let source = canonical_schema_import_codec(source);
    contract_profile(source, "shacl", SCHEMA_SHACL_PROFILE)
}

fn canonical_research_object_codec(profile: &str) -> &'static str {
    RESEARCH_OBJECT_CODECS
        .iter()
        .copied()
        .find(|candidate| *candidate == profile)
        .unwrap_or_else(|| panic!("unknown research-object codec `{profile}`"))
}

fn canonical_schema_import_codec(source: &str) -> &'static str {
    SCHEMA_IMPORT_CODECS
        .iter()
        .copied()
        .find(|candidate| *candidate == source)
        .unwrap_or_else(|| panic!("unknown schema import codec `{source}`"))
}

/// The combined RDF↔GTS matrix as a single deterministic, sorted-by-code JSON
/// array — the body of the generated `generated/rdf-loss-matrix.json` artifact.
///
/// This renders only the two direction ledgers ([`rdf_to_gts_loss_ledger`] /
/// [`gts_to_rdf_loss_ledger`]); for the full enumerable registry of every
/// registered `(from, to)` pair (RDF↔GTS directions plus every syntax/
/// projection transcode pair and the shapes projection), see
/// [`loss_matrix_json`].
pub fn rdf_gts_loss_matrix_json() -> String {
    let mut entries: Vec<LossEntry> = Vec::new();
    entries.extend_from_slice(rdf_to_gts_loss_ledger().entries());
    entries.extend_from_slice(gts_to_rdf_loss_ledger().entries());
    let ledger = LossLedger::contract(entries);
    render(ledger.entries(), false)
}

/// Syntax codecs: serialization formats that carry RDF triples/quads faithfully
/// (no semantic projection). Order is stable and matches the canonical list.
const SYNTAX_CODECS: &[&str] = &[
    "turtle",
    "ntriples",
    "nquads",
    "trig",
    "jsonld",
    "jsonld-star",
    "yaml-ld-star",
    "rdfxml",
    "gts",
    "owl-rdf12",
    "hextuples",
    "trix",
    "pack",
    "itp",
];

/// Projection codecs: lossy targets that select a semantic subset of the
/// source graph (decidable fragments, rule languages, foundational profiles).
pub const PROJECTION_CODECS: &[&str] = &[
    "owl-dl",
    "owl-el",
    "datalog",
    "n3",
    "nemo",
    "gufo",
    "canonical-rdf12",
];

/// Map a codec name to its `&'static str` literal.
///
/// Panics on any name not found in `SYNTAX_CODECS` or [`PROJECTION_CODECS`].
/// Hard-fail per the no-optionality doctrine.
pub fn canonical_codec_name(name: &str) -> &'static str {
    for s in SYNTAX_CODECS.iter().chain(PROJECTION_CODECS.iter()) {
        if *s == name {
            return s;
        }
    }
    panic!("unknown codec name: `{name}`");
}

/// `true` when the codec can carry named-graph (quad) information.
///
/// Panics on unknown codec name.
pub fn supports_quads(name: &str) -> bool {
    match canonical_codec_name(name) {
        "nquads" | "trig" | "jsonld" | "jsonld-star" | "yaml-ld-star" | "gts" | "hextuples"
        | "trix" | "pack" | "itp" => true,
        "turtle" | "ntriples" | "rdfxml" | "owl-rdf12" => false,
        // Projection codecs do not carry named graphs.
        "owl-dl" | "owl-el" | "datalog" | "n3" | "nemo" | "gufo" | "canonical-rdf12" => false,
        _ => unreachable!(),
    }
}

/// `true` when the codec can represent RDF-1.2 quoted triples (star syntax).
///
/// Panics on unknown codec name.
pub fn supports_stars(name: &str) -> bool {
    match canonical_codec_name(name) {
        "turtle" | "ntriples" | "nquads" | "trig" | "jsonld-star" | "yaml-ld-star" | "gts"
        | "owl-rdf12" | "pack" | "itp" => true,
        "jsonld" | "rdfxml" | "hextuples" | "trix" => false,
        // Projection codecs do not carry star syntax.
        "owl-dl" | "owl-el" | "datalog" | "n3" | "nemo" | "gufo" | "canonical-rdf12" => false,
        _ => unreachable!(),
    }
}

/// `true` when the codec is a projection (semantic subset) rather than a
/// syntax serialization.
///
/// Panics on unknown codec name.
pub fn is_projection(name: &str) -> bool {
    let n = canonical_codec_name(name);
    PROJECTION_CODECS.contains(&n)
}

/// The note carried by every `named-graph-dropped` contract entry
/// [`pair_loss_ledger`] emits, written ONCE so the two arms that record it cannot
/// drift into two different claims about the same behaviour.
///
/// It says DROPPED, and dropped is what the serializers do: a single-graph target
/// emits the default graph and nothing else, so a quad asserted in a named graph
/// leaves no trace in the output — its subject, predicate and object go with the
/// graph name. The note used to promise the quads were "folded into the default
/// graph", which was never true of any shipped codec, and folding is not the
/// behaviour to move the code toward either: re-asserting a named graph's
/// statements in the default graph would ASSERT content the source never asserted
/// there, which is a semantic change no transcode is licensed to make silently.
const NAMED_GRAPH_DROPPED_NOTE: &str = "The target syntax has no named-graph construct; a quad asserted in a named graph is \
     DROPPED entirely — statement and graph name alike — and only the default graph \
     survives. The quads are NOT folded into the default graph.";

/// `true` when the syntax codec can write a named graph that holds no row: TriG's
/// `<g> { }`, the JSON-LD family's `{"@id": g, "@graph": []}`, TriX's empty
/// `<graph>` element, a PACK's zero-row named partition and the declared graphs of
/// an ITP archive. N-Quads names a graph only on a row, the single-graph syntaxes have
/// no graph construct, and the frozen GTS payload has no declarations slot.
///
/// Panics on unknown codec name.
fn carries_empty_named_graphs(name: &str) -> bool {
    matches!(
        canonical_codec_name(name),
        "trig" | "jsonld" | "jsonld-star" | "yaml-ld-star" | "trix" | "pack" | "itp"
    )
}

/// The note on every registered [`LOSS_EMPTY_NAMED_GRAPH_DROPPED`] row.
const EMPTY_NAMED_GRAPH_DROPPED_NOTE: &str = "A named graph the source declares without any row has no spelling in the target \
     syntax, which names a graph only on a row or has no named-graph construct; each such \
     graph is DROPPED and recorded by name at run time.";

/// The registered profile of the runtime [`LOSS_EMPTY_NAMED_GRAPH_DROPPED`] code: one
/// row per non-identity syntax pair whose source can write a declared empty graph and
/// whose target cannot. Registry-only — [`pair_loss_ledger`] never emits it, because
/// the loss belongs to the datasets that declare an empty graph, not to the pair.
fn empty_named_graph_entries() -> Vec<LossEntry> {
    let mut entries = Vec::new();
    for &from in SYNTAX_CODECS {
        if !carries_empty_named_graphs(from) {
            continue;
        }
        for &to in SYNTAX_CODECS {
            if carries_empty_named_graphs(to) {
                continue;
            }
            entries.push(LossEntry {
                code: Cow::Borrowed(LOSS_EMPTY_NAMED_GRAPH_DROPPED),
                from: Cow::Borrowed(from),
                to: Cow::Borrowed(to),
                note: Cow::Borrowed(EMPTY_NAMED_GRAPH_DROPPED_NOTE),
                site: LossSite::Unspecified,
                subject: LossSubject::Absent,
                detail: Vec::new(),
            });
        }
    }
    entries
}

/// The registered losses of the exports of a logical unit ([`conversion`]): every code
/// for each record target, and [`conversion::ASSET`] alone for each RDF 1.2 target,
/// which holds the assertions and not the source documents.
fn logical_unit_export_entries() -> Vec<LossEntry> {
    let mut entries = Vec::new();
    for to in ["csv", "json"] {
        entries.extend_from_slice(contract_profile("unit", to, conversion::EXPORT).entries());
    }
    for to in [
        "trig12",
        "turtle12",
        "ntriples12",
        "nquads12",
        "rdf-1.2-dataset",
    ] {
        entries.extend_from_slice(contract_profile("unit", to, &[conversion::ASSET]).entries());
    }
    entries
}

/// Compute the static loss contract for a `from → to` transcoding pair.
///
/// Rules:
/// - `from` MUST be a syntax codec. Panics if `from` is a projection.
/// - If `from == to`, returns an empty ledger.
/// - Named-graph and star losses are accumulated as needed; projection targets
///   add a single per-target entry.
///
/// Panics on unknown codec names or a projection source.
pub fn pair_loss_ledger(from: &str, to: &str) -> LossLedger {
    let from = canonical_codec_name(from);
    let to = canonical_codec_name(to);

    assert!(
        !is_projection(from),
        "pair_loss_ledger: `from` must be a syntax codec, not projection `{from}`"
    );

    if from == to {
        return LossLedger::default();
    }

    // Build a contract entry for this `(from, to)` pair from `&'static str`
    // literals — zero-alloc, per the contract discipline (see [`LossEntry`]).
    let entry = |code: &'static str, note: &'static str| LossEntry {
        code: Cow::Borrowed(code),
        from: Cow::Borrowed(from),
        to: Cow::Borrowed(to),
        note: Cow::Borrowed(note),
        site: LossSite::Unspecified,
        subject: LossSubject::Absent,
        detail: Vec::new(),
    };

    let mut entries: Vec<LossEntry> = Vec::new();

    if is_projection(to) {
        if supports_quads(from) {
            entries.push(entry("named-graph-dropped", NAMED_GRAPH_DROPPED_NOTE));
        }
        let proj_entry = match to {
            "owl-dl" => entry(
                "owl-dl-projection",
                "Projection to OWL 2 DL: rules and constructs outside the decidable DL \
                 fragment are dropped; the result is a sound view.",
            ),
            "owl-el" => entry(
                "owl-el-projection",
                "Projection to the OWL 2 EL profile: constructs outside EL are dropped; \
                 the result is a sound, PTIME-decidable view.",
            ),
            "datalog" => entry(
                "datalog-projection",
                "Projection to Datalog: non-rule axioms and existentials outside the \
                 Datalog fragment are dropped.",
            ),
            "n3" => entry(
                "n3-projection",
                "Projection to Notation3 rules: validation-only and non-rule constructs \
                 are dropped.",
            ),
            "nemo" => entry(
                "nemo-projection",
                "Projection to Nemo existential rules: constructs outside the supported \
                 rule fragment are dropped.",
            ),
            "gufo" => entry(
                "gufo-projection",
                "Projection to gUFO foundational classes: structure without a gUFO \
                 correspondence is dropped.",
            ),
            "canonical-rdf12" => entry(
                "canonical-rdf12-projection",
                "Projection to the canonical RDF-1.2 logic form: non-logic RDF structure \
                 is dropped.",
            ),
            _ => unreachable!("unhandled projection codec `{to}`"),
        };
        entries.push(proj_entry);
    } else {
        // to is a syntax codec
        if supports_quads(from) && !supports_quads(to) {
            entries.push(entry("named-graph-dropped", NAMED_GRAPH_DROPPED_NOTE));
        }
        if supports_stars(from) && !supports_stars(to) {
            let star_entry = match to {
                "rdfxml" => entry(
                    "rdf12-star-unrepresentable",
                    "RDF/XML has no triple-term (RDF-1.2 quoted triple) syntax; reifying \
                     triples and their annotations are dropped.",
                ),
                "hextuples" => entry(
                    "rdf12-star-unrepresentable",
                    "HexTuples has no triple-term (RDF-1.2 quoted triple) column; reifying \
                     triples and their annotations are dropped.",
                ),
                "trix" => entry(
                    "rdf12-star-unrepresentable",
                    "TriX has no triple-term (RDF-1.2 quoted triple) element; reifying \
                     triples and their annotations are dropped.",
                ),
                "jsonld" => entry(
                    "rdf12-star-jsonld-rejected",
                    "The JSON-LD 1.1 serializer rejects RDF-1.2 quoted triples; reifying \
                     triples and their annotations are dropped (use jsonld-star or \
                     yaml-ld-star to retain them).",
                ),
                _ => unreachable!(
                    "supports_stars(from)=true but supports_stars({to})=false for unhandled target"
                ),
            };
            entries.push(star_entry);
        }
    }

    LossLedger::contract(entries)
}

/// Every [`LossEntry`] the transcode matrix and the shapes-projection profile
/// contribute: all non-identity `(from ∈ SYNTAX_CODECS) × (to ∈ SYNTAX_CODECS ∪
/// PROJECTION_CODECS)` pairs (via [`pair_loss_ledger`]) PLUS the non-syntax
/// `("shacl", "json-schema")` shapes projection ([`shacl_json_schema_entries`]).
///
/// This is one of the sources [`registry_entries`] folds in — together with the
/// RDF↔GTS direction ledgers — to build the enumerable registry that
/// [`loss_matrix_json`] renders and [`registry`] indexes. Order is unspecified;
/// callers sort as needed.
fn transcode_and_shapes_entries() -> Vec<LossEntry> {
    let all_targets: Vec<&str> = SYNTAX_CODECS
        .iter()
        .chain(PROJECTION_CODECS.iter())
        .copied()
        .collect();

    let mut entries: Vec<LossEntry> = Vec::new();
    for &from in SYNTAX_CODECS {
        for &to in &all_targets {
            if from == to {
                continue;
            }
            let ledger = pair_loss_ledger(from, to);
            entries.extend_from_slice(ledger.entries());
        }
    }
    entries.extend(shacl_json_schema_entries());
    entries
}

// ── Enumerable loss registry ─────────────────────────────────────────────────

/// The SHACL → JSON Schema/OpenAPI shapes projection's closed loss profile:
/// each `(code, note)` pair `shapes::json_schema::Ctx::record`/the
/// value-vocabulary `loss_entry` builders use (`crates/shapes/src/json_schema.rs`),
/// all recorded via the shared runtime [`LossLedger`].
///
/// The emitter matches every constraint kind explicitly, so each one is either
/// projected or recorded here under the SHACL parameter that declares it:
/// `sh:sparql` / `sh:expression` / `sh:nodeByExpression` and a custom
/// constraint component (`sh:ConstraintComponent`); property-level `sh:not`,
/// `sh:and`, `sh:or`, `sh:xone`, `sh:node`, `sh:qualifiedValueShape`,
/// `sh:closed`, `sh:uniqueLang true` and `sh:someValue` (a value is projected as
/// a node reference or a literal, never the value node's own properties); the
/// part of the SHACL 1.2 list components (`sh:minListLength`,
/// `sh:maxListLength`, `sh:uniqueMembers`, `sh:memberShape`) a list kept as
/// linked `@graph` nodes would need (a converted list's `@list` is judged
/// exactly); `sh:rootClass`; the part of `sh:pattern` a canonical
/// `xsd:integer` (a bare JSON number) would need, and a pattern past the
/// translation size bound; a range bound's comparison with an `xsd:double` or
/// `xsd:float` literal; a node shape's `sh:class`
/// (membership runs through `rdfs:subClassOf*` triples on other nodes) and the
/// constraints not well-formed on a node shape (`sh:minCount`, `sh:maxCount`,
/// `sh:uniqueLang`, `sh:qualifiedValueShape`); every property pair
/// (`sh:equals`, `sh:disjoint`, `sh:subsetOf`, `sh:lessThan`,
/// `sh:lessThanOrEquals`), whatever its path; `sh:uniqueValuesFor`;
/// `sh:closed sh:ByTypes`; a property shape whose path is not one predicate
/// (`sh:path`), whose value nodes `sh:values` or `sh:defaultValue` compute
/// (dropped whole, one entry per term), or that nests property shapes
/// (`sh:property`, on a property or member shape), a `sh:reifierShape` or
/// `sh:reificationRequired`; a shape whose `sh:deactivated` is a node
/// expression (projected as active, one entry on the shape,
/// `sh:deactivated`); and a constraint whose results carry a severity
/// outside the default conformance-disallow set (`sh:severity`). Everything
/// else is projected and records nothing: `sh:datatype`, `sh:nodeKind`,
/// `sh:in`, `sh:hasValue`, `sh:languageIn`, `sh:minLength`, `sh:maxLength` and
/// `sh:singleLine` on a property or node shape (a node shape's judge the focus
/// node's `@id`, or reject every node where only a literal could conform), and
/// `sh:nodeKind sh:TripleTerm` (a triple term projects as the JSON-LD-star
/// embedded node).
///
/// `sh:SPARQLTarget`-targeted shapes (`Target::Sparql` in
/// `crates/shapes/src/shapes.rs`) have no `$def` equivalent — the emitter has
/// no class extension to key a `$def` by — and are excluded from the compiled
/// schema, but (unlike a bare exclusion) each one records a `sh:SPARQLTarget`
/// loss on the shape's own subject rather than vanishing silently;
/// `sh:targetNode` / `sh:targetSubjectsOf` / `sh:targetObjectsOf` /
/// `sh:targetWhere`-targeted shapes (`Target::Node` and
/// `Target::NodeExpression` / `Target::SubjectsOf` / `Target::ObjectsOf` /
/// `Target::Where`) are the same story — none is a class extension, so none can
/// key a `$def`, and each records its own loss instead of vanishing (a shape's
/// `Target::ImplicitClass` — an implicit class target, the shape node being
/// itself a class — IS a class extension and genuinely gets a `$def`, so it
/// records no loss);
/// `value-vocabulary` covers an enum-with-no-members projection and
/// `value-vocabulary member` a dropped blank-node enum member. Mirrored here
/// (rather than depended-on from this crate) because `purrdf-core` never
/// depends on the `shapes` crate. The note text is behavioral (what is
/// dropped and why), never an issue/PR reference or a minted IRI.
const SHACL_JSON_SCHEMA_PROFILE: &[(&str, &str)] = &[
    (
        "plain:ieee-representability",
        "The plain numeric carrier preserves finite IEEE values as exact mathematical JSON \
         numbers, but unrestricted number membership does not establish single or double precision \
         representability. Original SHACL datatype validation remains mandatory. A finite \
         admitted enumeration or scalar constant proves this obligation and records no loss.",
    ),
    (
        "rdfs:range",
        "A predicate's rdfs:range names a value-vocabulary class that conflicts with (or is \
         shadowed by) an explicit sh:class on the same property; the range-derived enum $ref is \
         suppressed in favor of sh:class, and the conflict is recorded rather than silently \
         dropped.",
    ),
    (
        "sh:SPARQLTarget",
        "A shape targeted only via SHACL-AF sh:target/sh:SPARQLTarget (an arbitrary SPARQL \
         SELECT, not a class extension) has no closed-world JSON Schema equivalent; the shape is \
         excluded from the compiled $defs.",
    ),
    (
        "sh:disjoint",
        "A SHACL sh:disjoint constraint keeps the values apart from the nodes a property path (an \
         IRI or any other SHACL 1.2 path) reaches from the focus node; JSON Schema constrains \
         each property on its own and cannot relate one property's values to another path's, so \
         the constraint is dropped.",
    ),
    (
        "sh:equals",
        "A SHACL sh:equals constraint requires the values to be exactly the nodes a property path \
         (an IRI or any other SHACL 1.2 path) reaches from the focus node; JSON Schema constrains \
         each property on its own and cannot relate one property's values to another path's, so \
         the constraint is dropped.",
    ),
    (
        "sh:expression",
        "A SHACL-AF sh:expression node-expression constraint has no JSON Schema equivalent and is \
         dropped.",
    ),
    (
        "sh:lessThan",
        "A SHACL sh:lessThan constraint orders the values below every node a property path (an \
         IRI or any other SHACL 1.2 path) reaches from the focus node; JSON Schema constrains \
         each property on its own and cannot relate one property's values to another path's, so \
         the constraint is dropped.",
    ),
    (
        "sh:lessThanOrEquals",
        "A SHACL sh:lessThanOrEquals constraint orders the values at or below every node a \
         property path (an IRI or any other SHACL 1.2 path) reaches from the focus node; JSON \
         Schema constrains each property on its own and cannot relate one property's values to \
         another path's, so the constraint is dropped.",
    ),
    (
        "sh:maxListLength",
        "A SHACL 1.2 sh:maxListLength constraint bounds the member count of a list value node \
         (as maxItems) or focus node (as maxItems of its rdf:rest, less its own member); the \
         instance projection carries a list JSON-LD 1.1 converts (Processing Algorithms and \
         API 8.4.2) as its @list array, which the schema judges exactly; a list it keeps as \
         linked @graph nodes (a cell with another property, referenced twice, or an IRI) is a \
         node reference whose members hang off other @graph nodes, and a JSON Schema keyword \
         judges only the instance location it applies to and those beneath it ($ref resolves \
         schemas, never instance values), so for such a value the constraint is not checked.",
    ),
    (
        "sh:memberShape",
        "A SHACL 1.2 sh:memberShape constraint judges every member of a list value node or \
         focus node against a shape (as items); the instance projection carries a list \
         JSON-LD 1.1 converts (Processing Algorithms and API 8.4.2) as its @list array, which \
         the schema judges exactly; a list it keeps as linked @graph nodes (a cell with \
         another property, referenced twice, or an IRI) is a node reference whose members \
         hang off other @graph nodes, and a JSON Schema keyword judges only the instance \
         location it applies to and those beneath it ($ref resolves schemas, never instance \
         values), so for such a value the constraint is not checked.",
    ),
    (
        "sh:minListLength",
        "A SHACL 1.2 sh:minListLength constraint bounds the member count of a list value node \
         (as minItems) or focus node (as minItems of its rdf:rest, less its own member); the \
         instance projection carries a list JSON-LD 1.1 converts (Processing Algorithms and \
         API 8.4.2) as its @list array, which the schema judges exactly; a list it keeps as \
         linked @graph nodes (a cell with another property, referenced twice, or an IRI) is a \
         node reference whose members hang off other @graph nodes, and a JSON Schema keyword \
         judges only the instance location it applies to and those beneath it ($ref resolves \
         schemas, never instance values), so for such a value the constraint is not checked.",
    ),
    (
        "sh:class",
        "A sh:class constraint on a node shape (one class or a SHACL list of them) judges the \
         focus node's own class membership through the data graph's rdfs:subClassOf* triples, \
         which live on other @graph nodes; a JSON Schema keyword judges only the instance \
         location it applies to and those beneath it, so none reaches them, and the \
         constraint is dropped.",
    ),
    (
        "sh:closed sh:ByTypes",
        "A SHACL 1.2 sh:closed sh:ByTypes constraint permits the properties each value node's \
         own rdf:type values collect through the shapes graph; an object schema states one fixed \
         key set for every instance, so the object is left open and the constraint is dropped \
         (on a property shape, whose value nodes are node references, likewise).",
    ),
    (
        "sh:not",
        "A sh:not negation whose inner shape is not losslessly expressible as a JSON Schema \
         negation (or that appears at property/value position, where negating a base value \
         schema would be vacuous) is dropped rather than emitted unsoundly.",
    ),
    (
        "sh:nodeByExpression",
        "A SHACL 1.2 sh:nodeByExpression constraint computes its node shape from a node \
         expression evaluated against the data graph; a closed-world JSON Schema has no way to \
         express a shape that is not known until validation time, so the constraint is dropped.",
    ),
    (
        "sh:rootClass",
        "A SHACL 1.2 sh:rootClass constraint bounds class-valued value nodes (or the focus \
         node) by the data graph's rdfs:subClassOf hierarchy; a closed-world JSON Schema cannot \
         consult that hierarchy, so the constraint is dropped.",
    ),
    (
        "sh:someValue",
        "A SHACL 1.2 sh:someValue constraint on a property shape requires at least one of the \
         property's values to conform to a shape; the emitted value schema constrains each value \
         alone, so the constraint is dropped (on a node shape it is projected as sh:node is).",
    ),
    (
        "sh:sparql",
        "A SHACL-SPARQL constraint (sh:sparql) has no closed-world JSON Schema equivalent and is \
         dropped.",
    ),
    (
        "sh:subsetOf",
        "A SHACL 1.2 sh:subsetOf constraint requires every value to be among the nodes a property \
         path reaches from the focus node; JSON Schema constrains each property on its own and \
         cannot relate one property's values to another path's, so the constraint is dropped.",
    ),
    (
        "sh:targetNode",
        "A shape targeted only via sh:targetNode selects specific focus nodes (a constant, or \
         the output nodes of a node expression), not a class extension; it has no closed-world \
         JSON Schema $def and its constraints are not enforced by the emitted schema.",
    ),
    (
        "sh:targetObjectsOf",
        "A shape targeted only via sh:targetObjectsOf selects focus nodes by a predicate's \
         object position, not a class extension; no closed-world JSON Schema $def can be keyed \
         and its constraints are not enforced.",
    ),
    (
        "sh:targetSubjectsOf",
        "A shape targeted only via sh:targetSubjectsOf selects focus nodes by a predicate's \
         subject position, not a class extension; no closed-world JSON Schema $def can be keyed \
         and its constraints are not enforced.",
    ),
    (
        "sh:targetWhere",
        "A shape targeted via sh:targetWhere selects the nodes that conform to another shape, \
         not a class extension; it has no closed-world JSON Schema $def and its constraints are \
         not enforced by the emitted schema.",
    ),
    (
        "sh:uniqueMembers",
        "A SHACL 1.2 sh:uniqueMembers constraint (true: no repeated member; false: only a \
         list) judges a list value node or focus node (as uniqueItems); the instance \
         projection carries a list JSON-LD 1.1 converts (Processing Algorithms and API 8.4.2) \
         as its @list array, which the schema judges exactly; a list it keeps as linked \
         @graph nodes (a cell with another property, referenced twice, or an IRI) is a node \
         reference whose members hang off other @graph nodes, and a JSON Schema keyword \
         judges only the instance location it applies to and those beneath it ($ref resolves \
         schemas, never instance values), so for such a value the constraint is not checked. \
         On a node shape the focus node's own member (its rdf:first) is not compared with the \
         members of its rdf:rest, two instance locations no JSON Schema keyword relates.",
    ),
    (
        "sh:uniqueValuesFor",
        "A SHACL 1.2 sh:uniqueValuesFor constraint forbids two target nodes of a shape from \
         having exactly the same values for the listed properties; a JSON Schema judges one \
         instance alone (uniqueItems is uniqueness within one array, not across instances), so \
         the constraint is dropped.",
    ),
    (
        "sh:values",
        "A SHACL 1.2 property shape with sh:values takes the output nodes of a node expression \
         evaluated at validation as value nodes, which a JSON document does not carry; \
         projecting its constraints onto the document's own values would require what a \
         computed value supplies, so the property shape is dropped.",
    ),
    (
        "sh:deactivated",
        "A SHACL 1.2 shape whose sh:deactivated is a node expression is deactivated at the focus \
         nodes where the expression produces true; a JSON Schema cannot state a condition on the \
         focus node, so the shape is projected as active.",
    ),
    (
        "sh:defaultValue",
        "A SHACL 1.2 property shape with sh:defaultValue takes the output nodes of a node \
         expression as its value nodes when the property has no other value; a JSON document \
         does not carry them, and projecting the shape's constraints onto the document's own \
         values would require what the default supplies, so the property shape is dropped.",
    ),
    (
        "sh:and",
        "A sh:and constraint on a property shape judges each value node against shapes; a value \
         is projected as a node reference (its own properties live on its separate @graph node) \
         or a literal, so the value schema has nothing to judge and the constraint is dropped.",
    ),
    (
        "sh:or",
        "A sh:or constraint on a property shape judges each value node against shapes; a value is \
         projected as a node reference (its own properties live on its separate @graph node) or a \
         literal, so the value schema has nothing to judge and the constraint is dropped.",
    ),
    (
        "sh:xone",
        "A sh:xone constraint on a property shape judges each value node against shapes; a value \
         is projected as a node reference (its own properties live on its separate @graph node) \
         or a literal, so the value schema has nothing to judge and the constraint is dropped.",
    ),
    (
        "sh:node",
        "A sh:node constraint on a property shape judges each value node against a shape; a value \
         is projected as a node reference (its own properties live on its separate @graph node) \
         or a literal, so the value schema has nothing to judge and the constraint is dropped.",
    ),
    (
        "sh:qualifiedValueShape",
        "A sh:qualifiedValueShape constraint counts the value nodes that conform to a shape, \
         which the value schema cannot judge from a node reference; on a node shape, where it is \
         not well-formed, it judges the focus node itself, which an object schema describing the \
         node's properties does not state, so the constraint is dropped.",
    ),
    (
        "sh:closed",
        "A sh:closed true constraint on a property shape limits the properties of each value \
         node, which its node reference does not carry, so the constraint is dropped (on a node \
         shape it is projected as additionalProperties false).",
    ),
    (
        "sh:uniqueLang",
        "A sh:uniqueLang true constraint forbids two values sharing a language tag, which a \
         schema constraining each value alone cannot state; on a node shape, where it is not \
         well-formed, it judges the focus node itself, which an object schema describing the \
         node's properties does not state, so the constraint is dropped.",
    ),
    (
        "sh:ConstraintComponent",
        "A custom SPARQL-based constraint component (named in the note) validates through a \
         SPARQL query, which has no closed-world JSON Schema equivalent, so the constraint is \
         dropped.",
    ),
    (
        "sh:minCount",
        "A sh:minCount constraint on a node shape or a member shape, where it is not \
         well-formed, judges the focus node itself rather than a property's values, so the \
         constraint is dropped.",
    ),
    (
        "sh:maxCount",
        "A sh:maxCount constraint on a node shape or a member shape, where it is not \
         well-formed, judges the focus node itself rather than a property's values, so the \
         constraint is dropped.",
    ),
    (
        "sh:pattern",
        "A sh:pattern constraint. The schema judges the lexical form of every projected value \
         that carries one: a bare string, a literal object's @value, an IRI's @id (the full \
         IRI), rdf:nil and true/false (constants judged at compile time); every flag, i \
         included, has an exact ECMA-262 rewrite. It does not judge a canonical xsd:integer \
         projected as a bare JSON number: pattern judges strings only, and the integers whose \
         numerals a pattern matches (those starting with 1: 1, 10-19, 100-199, ...) are no \
         finite union of the intervals and residue classes minimum, maximum and multipleOf \
         state, so where the other constraints admit such an integer and no sh:in list makes \
         the admissible integers finite, that part is not checked; and a pattern whose \
         ECMA-262 translation exceeds the size bound is not emitted.",
    ),
    (
        "sh:minInclusive",
        "A sh:minInclusive constraint. A numeric bound compares a bare integer by \
         minimum/maximum and a typed literal of an integer-family or decimal datatype by an \
         order pattern on its lexical form (the forms on one side of a rational threshold are \
         a regular language), exactly; it does not judge an xsd:double or xsd:float literal, \
         whose lexical forms on one side of a bound are no regular language (among \
         0.0...01E<n> the value is at least 1 exactly when n exceeds the count of zeros, a \
         comparison no finite automaton, and no ECMA-262 backreference, makes), unless sh:in \
         makes those values finite. A temporal bound (xsd:dateTime, xsd:date, xsd:time) is \
         judged exactly, by order patterns on the lexical form over the XSD timeline, the \
         +-14:00 partial order between zoned and local values included.",
    ),
    (
        "sh:maxInclusive",
        "A sh:maxInclusive constraint. A numeric bound compares a bare integer by \
         minimum/maximum and a typed literal of an integer-family or decimal datatype by an \
         order pattern on its lexical form (the forms on one side of a rational threshold are \
         a regular language), exactly; it does not judge an xsd:double or xsd:float literal, \
         whose lexical forms on one side of a bound are no regular language (among \
         0.0...01E<n> the value is at least 1 exactly when n exceeds the count of zeros, a \
         comparison no finite automaton, and no ECMA-262 backreference, makes), unless sh:in \
         makes those values finite. A temporal bound (xsd:dateTime, xsd:date, xsd:time) is \
         judged exactly, by order patterns on the lexical form over the XSD timeline, the \
         +-14:00 partial order between zoned and local values included.",
    ),
    (
        "sh:minExclusive",
        "A sh:minExclusive constraint. A numeric bound compares a bare integer by \
         minimum/maximum and a typed literal of an integer-family or decimal datatype by an \
         order pattern on its lexical form (the forms on one side of a rational threshold are \
         a regular language), exactly; it does not judge an xsd:double or xsd:float literal, \
         whose lexical forms on one side of a bound are no regular language (among \
         0.0...01E<n> the value is at least 1 exactly when n exceeds the count of zeros, a \
         comparison no finite automaton, and no ECMA-262 backreference, makes), unless sh:in \
         makes those values finite. A temporal bound (xsd:dateTime, xsd:date, xsd:time) is \
         judged exactly, by order patterns on the lexical form over the XSD timeline, the \
         +-14:00 partial order between zoned and local values included.",
    ),
    (
        "sh:maxExclusive",
        "A sh:maxExclusive constraint. A numeric bound compares a bare integer by \
         minimum/maximum and a typed literal of an integer-family or decimal datatype by an \
         order pattern on its lexical form (the forms on one side of a rational threshold are \
         a regular language), exactly; it does not judge an xsd:double or xsd:float literal, \
         whose lexical forms on one side of a bound are no regular language (among \
         0.0...01E<n> the value is at least 1 exactly when n exceeds the count of zeros, a \
         comparison no finite automaton, and no ECMA-262 backreference, makes), unless sh:in \
         makes those values finite. A temporal bound (xsd:dateTime, xsd:date, xsd:time) is \
         judged exactly, by order patterns on the lexical form over the XSD timeline, the \
         +-14:00 partial order between zoned and local values included.",
    ),
    (
        "sh:path",
        "A property shape whose path is not one predicate (an inverse, sequence, alternative or \
         closure path) constrains no outgoing JSON property of the projected node, so the \
         property shape is dropped.",
    ),
    (
        "sh:property",
        "A property shape nested under a property shape or a member shape judges each value \
         node's (or member's) own properties, which live on that node's own @graph node; a \
         JSON Schema keyword judges only the instance location it applies to and those \
         beneath it, so none reaches them, and the nested shape is dropped.",
    ),
    (
        "sh:reifierShape",
        "A SHACL 1.2 sh:reifierShape constraint judges the reifiers of each value's triple, which \
         the projected value does not carry, so the constraint is dropped.",
    ),
    (
        "sh:reificationRequired",
        "A SHACL 1.2 sh:reificationRequired true constraint requires each value's triple to be \
         reified, which the projected value does not state, so the constraint is dropped.",
    ),
    (
        "sh:severity",
        "A constraint whose validation results carry a severity outside the default \
         conformance-disallow set (sh:Violation, sh:Warning, sh:Info) — sh:Debug, sh:Trace or a \
         custom severity, from the shape or a reifier annotation — never makes a node fail to \
         conform under that set, so the schema, which states conformance under it, does not \
         enforce the constraint.",
    ),
    (
        "value-vocabulary",
        "A value-vocabulary class projected to an enum $def has no seeded named-individual \
         members to enumerate; the $def is emitted with an empty enum and the omission is \
         recorded.",
    ),
    (
        "value-vocabulary member",
        "A value-vocabulary class's member is identified by a blank node rather than a named \
         individual, so it has no stable CURIE to enumerate; the member is dropped from the \
         projected enum.",
    ),
];

/// The JSON Schema → Pydantic v2 emitter's closed loss profile.  The emitter
/// preserves the source validation schema on Pydantic's JSON-schema surface,
/// but a Python annotation cannot enforce every JSON Schema vocabulary rule at
/// model-validation time.  Each runtime widening is therefore explicit and
/// located rather than hidden behind `Any` or a permissive scalar.
const JSON_SCHEMA_PYDANTIC_PROFILE: &[(&str, &str)] = &[
    (
        "array-contains-validation-dropped",
        "JSON Schema contains/minContains/maxContains constraints have no direct Pydantic v2 \
         field-annotation equivalent; the generated model validates the array container and \
         item type but does not enforce the contains predicate at runtime.",
    ),
    (
        "conditional-validation-dropped",
        "JSON Schema if/then/else dependent validation has no direct Pydantic v2 type-annotation \
         equivalent; the conditional is preserved in model_json_schema() but is not enforced by \
         model validation.",
    ),
    (
        "format-validation-widened",
        "A JSON Schema string format has no exact dependency-free Pydantic v2 standard-library \
         type; the generated runtime annotation accepts a strict string while \
         model_json_schema() retains the format.",
    ),
    (
        "inline-object-validation-widened",
        "A Pydantic model or TypedDict with named properties cannot enforce a JSON \
         Schema-valued additionalProperties assertion on every arbitrary extra value; named \
         fields and extra-key policy remain enforced while model_json_schema() retains the \
         complete object schema.",
    ),
    (
        "intersection-validation-widened",
        "JSON Schema allOf, or anyOf combined conjunctively with structural siblings, has no \
         exact general Pydantic v2 type annotation; runtime validation uses the representable \
         branch information while model_json_schema() retains the complete intersection.",
    ),
    (
        "keyword-validation-dropped",
        "A JSON Schema assertion keyword outside the emitter's closed annotation grammar cannot \
         be enforced by the generated Pydantic v2 runtime type; it remains present on \
         model_json_schema() and is recorded at its schema location.",
    ),
    (
        "negation-validation-dropped",
        "JSON Schema not has no Pydantic v2 type-annotation equivalent, so the generated \
         package evaluates the negated schema over the raw JSON input in a before-validator \
         with a closed keyword table. A negated schema using a keyword outside that table (a \
         regex-selected key, key names, dependencies, evaluation state, a format, content, a \
         non-integer multipleOf, or a pattern outside the common regex grammar) is not \
         evaluated: the positive carrier is validated while model_json_schema() retains the \
         negation.",
    ),
    (
        "one-of-validation-widened",
        "Pydantic v2 unions implement any-branch semantics and cannot enforce JSON Schema \
         oneOf's exactly-one matching rule; runtime validation uses a union while model_json_schema() \
         retains oneOf.",
    ),
];

/// The JSON Schema → LinkML 1.11 emitter's closed loss profile. LinkML carries
/// the representable schema structure directly, while each JSON Schema
/// assertion without an exact LinkML 1.11 metamodel expression is widened or
/// omitted explicitly at its JSON Pointer location.
const JSON_SCHEMA_LINKML_PROFILE: &[(&str, &str)] = &[
    (
        "additional-properties-validation-widened",
        "LinkML 1.11 has no per-class equivalent for JSON Schema's \
         additionalProperties policy or schema. Named attributes retain their constraints, but \
         acceptance of unlisted object keys is widened and recorded on the object schema.",
    ),
    (
        "array-contains-validation-dropped",
        "A JSON Schema contains is stated as a LinkML has_member, which requires one matching \
         member; LinkML 1.11 has no expression for a minContains above 1 or a maxContains, so \
         those match-count bounds are omitted, as is a contains on a schema the projection \
         renders as no slot expression.",
    ),
    (
        "conditional-validation-dropped",
        "JSON Schema if/then/else conditional validation has no LinkML 1.11 expression. \
         Independently representable carrier constraints remain, while the conditional \
         relationship is omitted.",
    ),
    (
        "dependency-validation-dropped",
        "JSON Schema dependentRequired/dependentSchemas validation has no LinkML 1.11 \
         expression. Attribute constraints remain, while cross-property dependencies are \
         omitted.",
    ),
    (
        "exclusive-bound-validation-widened",
        "LinkML 1.11 exposes inclusive minimum_value/maximum_value bounds but no exclusive \
         numeric bounds. An exclusive JSON Schema bound is projected as the corresponding \
         inclusive bound, widening acceptance at the boundary value.",
    ),
    (
        "format-validation-widened",
        "A JSON Schema format does not have an exact, uniformly enforced LinkML 1.11 \
         equivalent. The scalar carrier remains constrained and the format name is retained \
         when representable, while validation semantics are widened.",
    ),
    (
        "keyword-validation-dropped",
        "A JSON Schema assertion outside the emitter's closed LinkML 1.11 capability table has \
         no sound projection. The assertion is omitted and recorded at its schema location \
         rather than disappearing silently.",
    ),
    (
        "multiple-of-validation-dropped",
        "JSON Schema multipleOf has no LinkML 1.11 numeric expression. The numeric carrier and \
         other representable bounds remain, while divisibility validation is omitted.",
    ),
    (
        "non-scalar-enum-validation-widened",
        "LinkML 1.11 permissible values are scalar identifiers and cannot encode arbitrary JSON \
         object or array enum members. The representable carrier remains, while non-scalar \
         membership validation is widened.",
    ),
    (
        "property-count-validation-dropped",
        "JSON Schema minProperties/maxProperties assertions have no LinkML 1.11 class \
         expression. Named attributes and their requiredness remain, while total property-count \
         validation is omitted.",
    ),
    (
        "slot-identity-rehomed",
        "A source JSON property token without a caller-resolvable RDF identity is assigned to a \
         concrete URI under the caller's configured LinkML default prefix. The source token, \
         generated slot name, and assigned identity remain explicit in the projection report.",
    ),
    (
        "slot-name-policy-dropped",
        "The caller selected LinkML slot-name skipping for a JSON property whose spelling \
         cannot be emitted directly. The single property is omitted and its exact source \
         location remains explicit in the projection diagnostic.",
    ),
    (
        "string-length-validation-dropped",
        "JSON Schema minLength/maxLength assertions have no LinkML 1.11 slot expression. The \
         string carrier and representable pattern remain, while code-point length validation is \
         omitted.",
    ),
    (
        "tuple-array-validation-widened",
        "LinkML 1.11 lists are homogeneous and cannot preserve JSON Schema prefixItems or \
         position-specific item schemas. The list is projected to a sound common item carrier, \
         widening position-specific validation.",
    ),
    (
        "unevaluated-validation-dropped",
        "JSON Schema unevaluatedProperties/unevaluatedItems assertions depend on applicator \
         evaluation state that LinkML 1.11 does not expose. Representable local constraints \
         remain, while the unevaluated assertion is omitted.",
    ),
];

/// The JSON Schema → TypeScript 7.0 declaration emitter's closed loss profile.
/// The emitter targets the fixed `strict` + `exactOptionalPropertyTypes`
/// assignability relation over JSON values. TypeScript declarations preserve
/// the representable carrier graph, while every JSON Schema assertion without
/// an exact structural type expression is widened or omitted explicitly at its
/// JSON Pointer location.
const JSON_SCHEMA_TYPESCRIPT_PROFILE: &[(&str, &str)] = &[
    (
        "additional-properties-validation-widened",
        "TypeScript uses structural object compatibility and index signatures apply to every \
         string key, so it cannot constrain only JSON object properties not named by the schema. \
         Named properties retain their exact declarations while the extra-property policy or \
         value schema is widened.",
    ),
    (
        "array-contains-validation-dropped",
        "JSON Schema contains/minContains/maxContains assertions quantify matching array \
         elements and have no TypeScript assignability equivalent. Item and cardinality \
         declarations remain while the contains predicate and match count are omitted.",
    ),
    (
        "conditional-validation-dropped",
        "JSON Schema if/then/else validates one branch according to runtime instance content; a \
         general conditional relationship has no finite TypeScript declaration equivalent. \
         Independently representable carrier constraints remain.",
    ),
    (
        "dependency-validation-dropped",
        "JSON Schema dependentRequired/dependentSchemas assertions impose cross-property runtime \
         relationships that a general structural TypeScript declaration cannot enforce. \
         Individual property declarations remain.",
    ),
    (
        "integer-validation-widened",
        "TypeScript has one number type and cannot distinguish all JSON integers from fractional \
         numbers. The generated declaration retains the number carrier while integer-only \
         validation is widened.",
    ),
    (
        "keyword-validation-dropped",
        "A JSON Schema assertion outside the emitter's closed TypeScript 7.0 capability table has \
         no sound declaration projection. The assertion is omitted and recorded at its schema \
         location rather than disappearing silently.",
    ),
    (
        "negation-validation-dropped",
        "General JSON Schema not is a set complement over instance validation. TypeScript's \
         Exclude utility distributes over union members and cannot express that general \
         complement, so the positive carrier remains while negation is omitted.",
    ),
    (
        "numeric-validation-dropped",
        "JSON Schema minimum/maximum/exclusive bounds and multipleOf over infinitely many \
         numbers have no TypeScript expression: the only proper subtypes of number are unions of \
         numeric literals, and TypeScript has no complement of a literal within number. (Over a \
         finite const/enum the numbers that fail are left out, exactly.) Integer const/enum \
         values outside the IEEE-754 safe range also have no exact TypeScript number literal. \
         The numeric carrier or closest literal remains while the predicate or excess precision \
         is omitted.",
    ),
    (
        "object-literal-validation-widened",
        "A JSON Schema object-valued const or enum member requires exact key membership. \
         TypeScript can preserve every named literal field but structural compatibility still \
         accepts values with additional fields outside fresh-object checks.",
    ),
    (
        "one-of-validation-widened",
        "A TypeScript union implements any-branch assignability and cannot generally enforce JSON \
         Schema oneOf's exactly-one matching rule. Branch declarations remain as a union while \
         overlap exclusivity is widened.",
    ),
    (
        "pattern-properties-validation-dropped",
        "Arbitrary JSON Schema patternProperties regular expressions have no equivalent key-space \
         expression in TypeScript. Named and additional-property declarations remain while \
         regex-selected property validation is omitted.",
    ),
    (
        "property-count-validation-dropped",
        "JSON Schema minProperties/maxProperties count runtime object keys; TypeScript structural \
         declarations express named requiredness but cannot bound the total property count.",
    ),
    (
        "property-name-validation-dropped",
        "JSON Schema propertyNames validates every runtime object key with a schema, which a \
         general TypeScript string-key declaration cannot express. Property value declarations \
         remain while key validation is omitted.",
    ),
    (
        "string-validation-dropped",
        "JSON Schema minLength/maxLength, pattern, format, and content assertions are runtime \
         predicates without a general TypeScript string-type equivalent. The string carrier \
         remains while the predicate is omitted.",
    ),
    (
        "unevaluated-validation-dropped",
        "JSON Schema unevaluatedProperties/unevaluatedItems depends on applicator evaluation state \
         that TypeScript's structural type system does not expose. Representable local \
         declarations remain while the unevaluated assertion is omitted.",
    ),
    (
        "unique-items-validation-dropped",
        "JSON Schema uniqueItems compares runtime array values for equality. A TypeScript tuple \
         type constrains each position independently, so its pairs form a product of two item \
         sets, and the pairwise-distinct pairs over infinitely many items are no finite union of \
         products (among 3^n + 1 distinct items two share their membership in n products, and \
         their pair lies in none). Over finitely many scalar items the distinct sequences are \
         enumerated exactly, up to the compiler's union limit; otherwise item and length \
         declarations remain while uniqueness is omitted.",
    ),
];

/// The JSON Schema → GraphQL September 2025 type-system emitter's closed loss
/// profile. GraphQL separates input and output types and defines variable
/// coercion independently of JSON Schema validation. The emitter preserves the
/// representable carrier graph and records every remaining difference at its
/// JSON Pointer location; custom scalars are caller-owned behavior and are
/// never treated as an implicit exact validator.
const JSON_SCHEMA_GRAPHQL_PROFILE: &[(&str, &str)] = &[
    (
        "additional-properties-validation-narrowed",
        "GraphQL input objects reject every field not declared by the input type before resolver \
         execution. A JSON Schema object that permits additional properties therefore accepts \
         source keys that the generated GraphQL input type rejects; named fields remain \
         available and the narrowing is recorded on the object schema.",
    ),
    (
        "array-cardinality-validation-dropped",
        "GraphQL list types have no minimum- or maximum-length expression. The generated list \
         retains its item carrier while JSON Schema minItems/maxItems validation is omitted.",
    ),
    (
        "array-contains-validation-dropped",
        "JSON Schema contains/minContains/maxContains quantifies matching array elements. \
         GraphQL list input coercion has no corresponding predicate, so the item carrier remains \
         while contains validation is omitted.",
    ),
    (
        "conditional-validation-dropped",
        "JSON Schema if/then/else chooses validation constraints from runtime instance content. \
         GraphQL input object definitions cannot express that conditional relationship; \
         independently representable fields remain while the conditional is omitted.",
    ),
    (
        "custom-scalar-validation-delegated",
        "GraphQL SDL declares a custom scalar name but does not define its parseValue, \
         parseLiteral, or serialization behavior. Validation carried by the caller-named \
         fallback scalar is therefore delegated to application code and is not an exact \
         self-contained SDL projection.",
    ),
    (
        "dependency-validation-dropped",
        "JSON Schema dependentRequired/dependentSchemas imposes cross-field validation. GraphQL \
         input object definitions express each field independently and cannot enforce those \
         dependencies, so the relationship is omitted.",
    ),
    (
        "integer-domain-validation-delegated",
        "GraphQL Int accepts only signed 32-bit integers. A JSON Schema integer domain that is \
         not exactly that domain is carried through the caller-named fallback scalar, whose \
         integer acceptance behavior is application-defined.",
    ),
    (
        "intersection-validation-delegated",
        "General JSON Schema allOf is an intersection of validation sets. GraphQL has no input \
         intersection type, so a non-mergeable intersection is carried through the \
         caller-named fallback scalar and its validation is delegated.",
    ),
    (
        "keyword-validation-delegated",
        "A JSON Schema assertion outside the emitter's closed GraphQL capability table has no \
         sound SDL expression. Its value is carried through the caller-named fallback scalar \
         and the assertion is recorded rather than silently treated as enforced.",
    ),
    (
        "negation-validation-delegated",
        "JSON Schema not is a complement of an instance-validation set. GraphQL input types have \
         no complement operator, so the value is carried through the caller-named fallback \
         scalar and negation validation is delegated.",
    ),
    (
        "nullable-presence-validation-widened",
        "GraphQL uses one nullable field form for both omission and an explicit null. JSON Schema \
         can distinguish required nullable properties from optional non-null properties; either \
         source distinction must be widened when represented by a nullable GraphQL input field.",
    ),
    (
        "numeric-validation-dropped",
        "GraphQL Int and Float types do not express JSON Schema bounds, exclusive bounds, or \
         multipleOf. The built-in numeric carrier remains while those runtime predicates are \
         omitted.",
    ),
    (
        "one-of-validation-delegated",
        "JSON Schema oneOf requires exactly one branch to validate. GraphQL has no input union \
         with exactly-one validation semantics, so a non-finite oneOf is carried through the \
         caller-named fallback scalar and exclusivity is delegated.",
    ),
    (
        "pattern-properties-validation-changed",
        "JSON Schema patternProperties can admit dynamic regex-selected keys and can add \
         conjunctive validation to declared keys. GraphQL input objects instead expose a fixed \
         field set with one type per field, so dynamic keys are narrowed while overlapping \
         declared-field validation may be widened.",
    ),
    (
        "property-count-validation-dropped",
        "JSON Schema minProperties/maxProperties counts runtime object keys. GraphQL input object \
         definitions express field requiredness but cannot bound the total supplied-field count.",
    ),
    (
        "property-name-validation-changed",
        "JSON Schema propertyNames validates every runtime key, including declared properties. \
         GraphQL input objects expose only a fixed declared field set: unknown names are narrowed, \
         while a source property-name rule that rejects a generated declared field is not \
         enforced and may widen acceptance.",
    ),
    (
        "recursive-input-nullability-relaxed",
        "GraphQL forbids an unbroken cycle of singular non-null input-object fields because no \
         finite value can satisfy it. The emitter makes one deterministic cycle edge nullable \
         and records that required/non-null source constraint at the field location.",
    ),
    (
        "singleton-list-coercion-widened",
        "GraphQL variable coercion accepts a non-list value for list input and wraps it as a \
         single-element list. JSON Schema array validation rejects that same non-array value, so \
         every generated list input has this explicit coercion widening.",
    ),
    (
        "string-validation-dropped",
        "GraphQL String has no length, regular-expression, format, or content assertion. The \
         string carrier remains while JSON Schema string predicates are omitted.",
    ),
    (
        "tuple-array-validation-delegated",
        "JSON Schema prefixItems and closed tuple tails assign schemas by array position. GraphQL \
         lists are homogeneous, so a non-homogeneous tuple is carried through the caller-named \
         fallback scalar and position-specific validation is delegated.",
    ),
    (
        "unevaluated-validation-dropped",
        "JSON Schema unevaluatedProperties/unevaluatedItems depends on applicator evaluation \
         state that GraphQL input coercion does not expose. Representable local fields and items \
         remain while the unevaluated assertion is omitted.",
    ),
    (
        "union-validation-delegated",
        "A JSON Schema anyOf is carried as a @oneOf input object and an output union when every \
         value selects one alternative, by its JSON kind or, among object alternatives, by a \
         required key no other alternative declares. A type-array union, or an anyOf whose \
         alternatives overlap so a value would satisfy several, has no exactly-one-field input \
         GraphQL could coerce it through; it is carried through the caller-named fallback \
         scalar and branch validation is delegated.",
    ),
    (
        "unique-items-validation-dropped",
        "JSON Schema uniqueItems compares runtime array values for equality. GraphQL list input \
         coercion cannot require pairwise-distinct elements, so item validation remains while \
         uniqueness is omitted.",
    ),
];

/// Closed reverse profile shared by the five fixed schema-language carriers
/// interpreted as SHACL. The adapters normalize their native document or
/// verified generated-package contract into one ordered schema model before
/// lowering, so the semantic loss families are deliberately identical across
/// sources. Locations retain the native source path or JSON Pointer.
const SCHEMA_SHACL_PROFILE: &[(&str, &str)] = &[
    (
        "additional-properties-schema-widened",
        "A schema-valued additionalProperties assertion constrains arbitrary object members, \
         while SHACL Core closure can only reject unlisted direct predicates. Named properties \
         remain constrained and the arbitrary-value schema is widened.",
    ),
    (
        "annotation-dropped",
        "A schema title, description, comment, example, default, deprecation marker, or native \
         documentation annotation has no exact validation meaning in the imported SHACL shape \
         and is omitted.",
    ),
    (
        "array-contains-validation-dropped",
        "Schema contains/minContains/maxContains assertions quantify matching array members; \
         the imported SHACL property retains item and total-cardinality constraints but cannot \
         express that independent match count exactly.",
    ),
    (
        "boolean-schema-dropped",
        "A standalone true or false schema has no class-targeted SHACL shape identity. The \
         definition is omitted rather than inventing a caller vocabulary term.",
    ),
    (
        "conditional-validation-dropped",
        "Schema if/then/else validation chooses constraints from runtime object content. SHACL \
         Core has no equivalent conditional constraint, so independently representable \
         constraints remain and the conditional relationship is omitted.",
    ),
    (
        "content-validation-dropped",
        "String contentEncoding/contentMediaType/contentSchema assertions describe or validate \
         an embedded representation. SHACL Core constrains the RDF literal itself and cannot \
         reproduce that nested content contract.",
    ),
    (
        "dependency-validation-dropped",
        "dependentRequired/dependentSchemas or an equivalent native cross-field dependency has \
         no exact SHACL Core property-shape expression. Individual properties remain while the \
         dependency is omitted.",
    ),
    (
        "enum-metadata-dropped",
        "A schema enum member's generated symbol, title, description, or other parallel metadata \
         is not part of SHACL membership semantics and is omitted while the finite values remain.",
    ),
    (
        "format-validation-widened",
        "A string format without one exact caller-identifiable RDF datatype is imported as its \
         scalar carrier. PurRDF does not mint or guess a datatype IRI, so format validation is \
         widened and recorded.",
    ),
    (
        "multiple-of-validation-dropped",
        "A numeric multipleOf assertion has no SHACL Core numeric facet. Datatype and range \
         bounds remain while divisibility validation is omitted.",
    ),
    (
        "non-object-definition-dropped",
        "A top-level schema definition describes a scalar, array, finite value set, or alias \
         rather than a class-shaped object. Without a caller-supplied class/property use site it \
         cannot become a top-level SHACL node shape and is omitted.",
    ),
    (
        "numeric-lexical-form-normalized",
        "A JSON/native numeric value carries numeric value but not the original RDF literal \
         lexical form or derived XSD datatype. The importer uses the canonical configured \
         numeric carrier, so that lexical distinction is normalized.",
    ),
    (
        "object-key-validation-dropped",
        "patternProperties/propertyNames or an equivalent native dynamic-key rule constrains \
         JSON member names. Direct SHACL predicate paths retain named properties, but the \
         dynamic key-space rule is omitted.",
    ),
    (
        "property-count-validation-dropped",
        "minProperties/maxProperties counts JSON object members independently of named \
         predicates. SHACL property shapes retain named requiredness but cannot bound the total \
         predicate count with a Core constraint.",
    ),
    (
        "schema-applicator-dropped",
        "A schema logical applicator cannot be lowered to an equivalent finite SHACL \
         and/or/xone/not shape at its position. Independently representable constraints remain \
         and the applicator is omitted.",
    ),
    (
        "schema-identity-dropped",
        "A schema document identifier, anchor, dialect declaration, generated package identity, \
         or native module identity is not a SHACL vocabulary term. Caller-owned class and \
         property IRIs remain; the carrier identity is omitted.",
    ),
    (
        "tuple-validation-widened",
        "Position-specific prefixItems/additionalItems or an equivalent tuple type has no direct \
         RDF multi-value ordering contract on one predicate. Common item/cardinality constraints \
         remain and positional validation is widened.",
    ),
    (
        "unevaluated-validation-dropped",
        "unevaluatedProperties/unevaluatedItems depends on schema-applicator evaluation state \
         that SHACL Core does not expose. Local closure, named properties, and item constraints \
         remain while the evaluation-state assertion is omitted.",
    ),
    (
        "unique-items-validation-dropped",
        "uniqueItems constrains duplicate JSON array members. RDF predicate values are a set in \
         the data model, so the serialized-array assertion has no distinct imported SHACL \
         constraint and is omitted.",
    ),
    (
        "unknown-keyword-dropped",
        "A valid extension or assertion outside the fixed importer capability table has no \
         reviewed SHACL interpretation. It is omitted with a located entry rather than silently \
         ignored or guessed.",
    ),
    (
        "value-term-kind-widened",
        "The schema carrier admits values whose RDF term kind or exact datatype cannot be \
         recovered uniquely. The importer retains the representable scalar/node carrier and \
         records the unresolved term-kind distinction.",
    ),
];

/// Build the runtime-shaped [`LossEntry`] rows for the
/// `("shacl", "json-schema")` shapes profile from [`SHACL_JSON_SCHEMA_PROFILE`]
/// — one contract entry per declared `(code, note)` pair, `location: None`
/// (the registry enumerates the closed set of possible codes, not a specific
/// occurrence).
fn shacl_json_schema_entries() -> Vec<LossEntry> {
    SHACL_JSON_SCHEMA_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed("shacl"),
            to: Cow::Borrowed("json-schema"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// Build the static contract rows for the
/// `("json-schema", "pydantic-v2")` projection profile.
fn json_schema_pydantic_entries() -> Vec<LossEntry> {
    JSON_SCHEMA_PYDANTIC_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed("json-schema"),
            to: Cow::Borrowed("pydantic-v2"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// Build the static contract rows for the
/// `("json-schema", "linkml-1.11")` projection profile.
fn json_schema_linkml_entries() -> Vec<LossEntry> {
    JSON_SCHEMA_LINKML_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed("json-schema"),
            to: Cow::Borrowed("linkml-1.11"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// Build the static contract rows for the
/// `("json-schema", "typescript-7.0")` projection profile.
fn json_schema_typescript_entries() -> Vec<LossEntry> {
    JSON_SCHEMA_TYPESCRIPT_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed("json-schema"),
            to: Cow::Borrowed("typescript-7.0"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// Build the static contract rows for the
/// `("json-schema", "graphql-september-2025")` projection profile.
fn json_schema_graphql_entries() -> Vec<LossEntry> {
    JSON_SCHEMA_GRAPHQL_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed("json-schema"),
            to: Cow::Borrowed("graphql-september-2025"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// Build static contract rows for one fixed schema-language→SHACL importer.
fn schema_shacl_entries(source: &'static str) -> Vec<LossEntry> {
    SCHEMA_SHACL_PROFILE
        .iter()
        .map(|&(code, note)| LossEntry {
            code: Cow::Borrowed(code),
            from: Cow::Borrowed(source),
            to: Cow::Borrowed("shacl"),
            note: Cow::Borrowed(note),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        })
        .collect()
}

/// The single source of truth every enumerable-registry consumer reads: the
/// RDF↔GTS direction ledgers ([`rdf_to_gts_loss_ledger`] /
/// [`gts_to_rdf_loss_ledger`]), RDF↔OKF direction ledgers
/// ([`rdf_to_okf_loss_ledger`] / [`okf_to_rdf_loss_ledger`]), RDF↔LPG
/// ([`rdf_to_lpg_loss_ledger`] / [`lpg_to_rdf_loss_ledger`]), RDF→OBO Graphs
/// ([`rdf_to_obo_graphs_loss_ledger`]), RDF→SKOS ([`rdf_to_skos_loss_ledger`]),
/// RDF→curated CSVW terms ([`rdf_to_csvw_terms_loss_ledger`]),
/// every bidirectional versioned research-object profile, plus
/// [`transcode_and_shapes_entries`] (the full
/// syntax/projection transcode matrix over `SYNTAX_CODECS` × `(SYNTAX_CODECS ∪
/// PROJECTION_CODECS)` and the non-syntax shapes pair `("shacl", "json-schema")`),
/// the registered profile of the runtime [`LOSS_EMPTY_NAMED_GRAPH_DROPPED`] code
/// ([`empty_named_graph_entries`]), the exports of a logical unit
/// ([`logical_unit_export_entries`]), and the standalone JSON Schema emitter profiles.
///
/// [`loss_matrix_json`] renders these rows (with their `note` text intact) and
/// [`LossProfile::builtin`] indexes their pair-scoped code descriptions — both
/// derive from this ONE function, so the rendered matrix and the
/// `registered_pairs()`/`profile_for()` contract can never drift apart. Order
/// is unspecified; callers sort as needed.
fn registry_entries() -> Vec<LossEntry> {
    let mut entries: Vec<LossEntry> = Vec::new();
    entries.extend_from_slice(rdf_to_gts_loss_ledger().entries());
    entries.extend_from_slice(gts_to_rdf_loss_ledger().entries());
    entries.extend_from_slice(gts_to_columnar_loss_ledger().entries());
    entries.extend_from_slice(rdf_to_okf_loss_ledger().entries());
    entries.extend_from_slice(okf_to_rdf_loss_ledger().entries());
    entries.extend_from_slice(rdf_to_lpg_loss_ledger().entries());
    entries.extend_from_slice(lpg_to_rdf_loss_ledger().entries());
    entries.extend_from_slice(rdf_to_obo_graphs_loss_ledger().entries());
    entries.extend_from_slice(rdf_to_skos_loss_ledger().entries());
    entries.extend_from_slice(rdf_to_csvw_terms_loss_ledger().entries());
    for profile in RESEARCH_OBJECT_CODECS {
        entries.extend_from_slice(rdf_to_research_object_loss_ledger(profile).entries());
        entries.extend_from_slice(research_object_to_rdf_loss_ledger(profile).entries());
    }
    entries.extend(transcode_and_shapes_entries());
    entries.extend(empty_named_graph_entries());
    entries.extend(logical_unit_export_entries());
    entries.extend(json_schema_pydantic_entries());
    entries.extend(json_schema_linkml_entries());
    entries.extend(json_schema_typescript_entries());
    entries.extend(json_schema_graphql_entries());
    for source in SCHEMA_IMPORT_CODECS {
        entries.extend(schema_shacl_entries(source));
    }
    entries
}

/// The enumerable loss registry as deterministic JSON: every `(from, to)` pair
/// [`registered_pairs`] reports — the RDF↔GTS directions, every non-identity
/// syntax/projection transcode pair, the shapes projection, and schema-language
/// emitter profiles — rendered from `registry_entries` sorted by
/// `(from, to, code)`.
/// Unlike a single [`LossLedger::contract`], codes are NOT assumed unique here
/// — the same code recurs for different `(from, to)` pairs.
///
/// The acceptance criterion this enumerator satisfies: the set of
/// `(from, to)` pairs this renders is exactly `registered_pairs()` (see the
/// `loss_matrix_json_pairs_match_registered_pairs` test). The rendered output
/// is committed at `generated/transcode-loss-matrix.json`. For the narrower
/// RDF↔GTS-only view committed at `generated/rdf-loss-matrix.json`, see
/// [`rdf_gts_loss_matrix_json`].
pub fn loss_matrix_json() -> String {
    let mut entries = registry_entries();

    // Sort by (from, to, code) for full determinism.
    entries.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| a.to.cmp(&b.to))
            .then_with(|| a.code.cmp(&b.code))
    });

    render(&entries, false)
}

/// Every `(from, to)` pair with a registered loss profile: the RDF↔GTS
/// directions, graph/tabular/view profiles, every non-identity syntax/projection
/// transcode pair, the shapes projection, and schema-language emitter profiles.
pub fn registered_pairs() -> impl Iterator<Item = (&'static str, &'static str)> {
    profile::builtin_pairs()
}

/// The closed set of loss codes a `from -> to` conversion may drop, per the
/// enumerable registry.
///
/// Empty when the pair is unregistered (an identity pair, or one this crate
/// has no declared profile for) — never a panic, since callers may probe
/// arbitrary pairs to check whether a profile is known.
pub fn profile_for(from: &str, to: &str) -> BTreeSet<&'static str> {
    profile::builtin_codes(from, to).collect()
}

// ── Sound + complete verification surface ────────────────────────────────────
//
// A runtime `record`-discipline [`LossLedger`] gives exactly three verifiable
// promises about one conversion, and every one of them is checkable without
// serde or any dependency beyond this module:
//
// - **lossless**: [`LossLedger::is_empty`] — nothing was dropped at all. No
//   dedicated helper is needed; this is the existing method.
// - **complete**: [`check_ledger_complete`]/[`assert_ledger_complete`] — the
//   set of codes `ledger` actually recorded exactly matches the caller's
//   declared `expected_codes`. A code missing from `ledger` means a
//   construct vanished silently instead of being declared; a code `ledger`
//   recorded that is NOT in `expected_codes` means the caller's declaration
//   has drifted behind reality (a new/changed loss nobody updated the test
//   for) — both directions are "incomplete" in the sense this check cares
//   about.
// - **sound**: [`check_ledger_sound`]/[`assert_ledger_sound`] — every code the
//   ledger actually recorded is inside the declared [`profile_for`] contract
//   for that `(from, to)` pair. A recorded code OUTSIDE the profile is an
//   *unintentional* loss reaching the ledger — the live "this is a bug" case;
//   this is also the exact definition the rendered `"intentional"` JSON field
//   derives from (see [`render`]) — `intentional` is never stored, only
//   computed as membership in [`profile_for`].
//
// Each check has a `Result`-returning core (composable, testable without
// unwinding) and a panicking `assert_*` wrapper (for direct use in tests and
// call-site invariants) — the crate's existing style for hard-fail checks
// (e.g. [`LossLedger::contract`]'s duplicate-code assertion).

/// Verify the set of codes `ledger` actually recorded exactly matches
/// `expected_codes` — "complete" meaning every expected dropped construct is
/// recorded (no silent loss) AND nothing outside `expected_codes` slipped in
/// unnoticed (no undeclared drift). Order and duplicate occurrences in
/// `ledger` are irrelevant; only the set of distinct codes is compared.
///
/// # Errors
///
/// Returns `Err` naming every code missing from `ledger` and/or every code
/// `ledger` recorded that is not in `expected_codes`, when the two sets
/// differ. The owned refusal retains both distinct code lists in lexical order
/// and remains inspectable after the ledger and expected inputs are dropped.
pub fn check_ledger_complete(
    ledger: &LossLedger,
    expected_codes: &[&str],
) -> Result<(), LossCompletenessError> {
    let present: BTreeSet<&str> = ledger.entries().iter().map(|e| e.code.as_ref()).collect();
    let expected: BTreeSet<&str> = expected_codes.iter().copied().collect();
    let missing: Vec<String> = expected
        .difference(&present)
        .map(|code| (*code).to_owned())
        .collect();
    let unexpected: Vec<String> = present
        .difference(&expected)
        .map(|code| (*code).to_owned())
        .collect();
    if missing.is_empty() && unexpected.is_empty() {
        return Ok(());
    }
    Err(LossCompletenessError::new(missing, unexpected))
}

/// Panicking wrapper over [`check_ledger_complete`]: the set of codes
/// `ledger` recorded MUST exactly match `expected_codes`.
///
/// # Panics
///
/// Panics with the same message [`check_ledger_complete`] would return as
/// `Err`, when the two code sets differ in either direction.
pub fn assert_ledger_complete(ledger: &LossLedger, expected_codes: &[&str]) {
    if let Err(message) = check_ledger_complete(ledger, expected_codes) {
        panic!("{message}");
    }
}

/// Verify every code `ledger` actually recorded is a member of
/// `profile_for(from, to)` — "sound" meaning nothing surprising reached the
/// ledger. A code outside the declared profile is flagged by name: it is an
/// undeclared, unintentional loss (a bug), never an accepted contract.
///
/// # Errors
///
/// Returns `Err` naming the first offending code when an entry has a different
/// conversion pair or a code outside `profile_for(from, to)`. The refusal
/// borrows its original operands from the ledger and requested pair, independently
/// of the temporary built-in profile. Use `into_owned()` to retain it beyond
/// those inputs.
pub fn check_ledger_sound<'a>(
    ledger: &'a LossLedger,
    from: &'a str,
    to: &'a str,
) -> Result<(), LossSoundnessError<&'a str>> {
    check_ledger_sound_in(&LossProfile::builtin(), ledger, from, to)
}

/// Check each original entry's pair and code against an explicit profile.
///
/// The first refusal borrows its original code and pair operands; it allocates
/// nothing and does not borrow the profile. Empty ledgers remain sound,
/// including for unregistered pairs.
pub fn check_ledger_sound_in<'a>(
    profile: &LossProfile,
    ledger: &'a LossLedger,
    from: &'a str,
    to: &'a str,
) -> Result<(), LossSoundnessError<&'a str>> {
    for entry in ledger.entries() {
        if entry.from != from || entry.to != to {
            return Err(LossSoundnessError::PairMismatch {
                code: &entry.code,
                actual_from: &entry.from,
                actual_to: &entry.to,
                expected_from: from,
                expected_to: to,
            });
        }
        if profile.description(from, to, &entry.code).is_none() {
            return Err(LossSoundnessError::UnregisteredCode {
                code: &entry.code,
                from: &entry.from,
                to: &entry.to,
            });
        }
    }
    Ok(())
}

/// Panicking wrapper over [`check_ledger_sound`]: every code `ledger`
/// recorded MUST be a member of `profile_for(from, to)`.
///
/// # Panics
///
/// Panics with the same message [`check_ledger_sound`] would return as `Err`,
/// when `ledger` carries at least one code outside the declared profile.
pub fn assert_ledger_sound(ledger: &LossLedger, from: &str, to: &str) {
    if let Err(message) = check_ledger_sound(ledger, from, to) {
        panic!("{message}");
    }
}

/// Render already-sorted entries to deterministic JSON: 2-space indent, fixed
/// field order, trailing newline.
///
/// Hand-rolled to avoid pulling serde into the kernel rlib (the crate does not
/// depend on it). Codes are NOT assumed unique — callers sort first; this
/// function only renders. `emit_location` gates the `location` field: the
/// static-contract renders ([`rdf_gts_loss_matrix_json`], [`loss_matrix_json`])
/// pass `false` so the committed artifacts stay byte-identical (contract
/// entries never carry a location anyway); [`LossLedger::render_json`] passes
/// `true` so a runtime `record`-discipline location is visible.
fn render(entries: &[LossEntry], emit_location: bool) -> String {
    render_in(entries, emit_location, &LossProfile::builtin())
}

fn render_in(entries: &[LossEntry], emit_location: bool, profile: &LossProfile) -> String {
    let mut out = String::from("[\n");
    for (i, entry) in entries.iter().enumerate() {
        out.push_str("  {\n");
        push_field(&mut out, "code", entry.code.as_ref(), false);
        push_field(&mut out, "from", entry.from.as_ref(), false);
        push_field(&mut out, "to", entry.to.as_ref(), false);
        // `intentional` is not stored — it is 100% derivable from soundness's own
        // definition (see `check_ledger_sound`): a recorded code is intentional
        // iff it is a member of the declared profile for its `(from, to)` pair.
        // Deriving here (rather than trusting a caller-set bool) makes the two
        // impossible to drift apart.
        let intentional = profile
            .description(&entry.from, &entry.to, &entry.code)
            .is_some();
        push_bool_field(&mut out, "intentional", intentional);
        push_field(&mut out, "note", entry.note.as_ref(), !emit_location);
        if emit_location {
            let mut writer = occurrence::JsonWriter::new(&mut out);
            writer.member_line("site", |w| w.site(&entry.site), false);
            writer.member_line("subject", |w| w.subject(&entry.subject), false);
            writer.member_line("detail", |w| w.details(&entry.detail), true);
        }
        out.push_str("  }");
        if i + 1 < entries.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("]\n");
    out
}

/// Wrap an already-sorted runtime ledger's [`render`] output (with locations)
/// in the versioned envelope `{ "schema_version": 2, "losses": [ ... ] }` —
/// the schema [`LossLedger::render_json`] exposes. `schema_version` is a plain
/// integer bumped only on a breaking shape change to this envelope.
fn render_versioned(entries: &[LossEntry], profile: &LossProfile) -> String {
    let array = render_in(entries, true, profile);
    let mut out = String::from("{\n  \"schema_version\": 2,\n  \"losses\": ");
    for (i, line) in array.lines().enumerate() {
        if i > 0 {
            out.push('\n');
            out.push_str("  ");
        }
        out.push_str(line);
    }
    out.push_str("\n}\n");
    out
}

/// Append `  "key": "value",\n` (or no trailing comma when `last`).
fn push_field(out: &mut String, key: &str, value: &str, last: bool) {
    out.push_str("    \"");
    out.push_str(key);
    out.push_str("\": \"");
    escape_json_into(out, value);
    out.push('"');
    if !last {
        out.push(',');
    }
    out.push('\n');
}

/// Append `  "key": true|false,\n` (booleans are never the last field here).
fn push_bool_field(out: &mut String, key: &str, value: bool) {
    out.push_str("    \"");
    out.push_str(key);
    out.push_str("\": ");
    out.push_str(if value { "true" } else { "false" });
    out.push_str(",\n");
}

/// Escape a string per the JSON string grammar (RFC 8259) into `out`: the
/// workspace's one JSON escape law, [`purrdf_iri::json_escape`], in its
/// [`JsonEscapes::ShortForms`] spelling (`\b` and `\f` short, as this ledger
/// always has).
fn escape_json_into(out: &mut String, value: &str) {
    push_body(out, value, JsonEscapes::ShortForms);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The intentional loss codes this ledger is required to enumerate.
    /// `direction-dropped` was retired once `Term.direction` round-tripped
    /// losslessly, and `multi-reifier-collapsed` once reifier-id-keyed
    /// `Graph.reifiers` did the same; neither is an accepted loss any more.
    const EXPECTED_CODES: [&str; 3] = [
        "blob-bytes-absent",
        "bnode-scope-flatten",
        "language-tag-case-folded",
    ];

    fn matrix_codes() -> Vec<String> {
        let mut codes: Vec<String> = Vec::new();
        for entry in rdf_to_gts_loss_ledger().entries() {
            codes.push(entry.code.to_string());
        }
        for entry in gts_to_rdf_loss_ledger().entries() {
            codes.push(entry.code.to_string());
        }
        codes.sort();
        codes
    }

    #[test]
    fn render_is_deterministic() {
        assert_eq!(rdf_gts_loss_matrix_json(), rdf_gts_loss_matrix_json());
        let ledger = rdf_to_gts_loss_ledger();
        assert_eq!(ledger.render_json(), ledger.render_json());
    }

    #[test]
    fn all_intentional_codes_present() {
        let codes = matrix_codes();
        for expected in EXPECTED_CODES {
            assert!(
                codes.iter().any(|c| c == expected),
                "missing intentional loss code `{expected}`"
            );
        }
        assert_eq!(codes.len(), EXPECTED_CODES.len(), "unexpected extra codes");
    }

    /// `intentional` is not a stored field; it is derived at render time as
    /// membership in [`profile_for`] (see `render`'s `intentional` binding).
    /// This is the falsifiable proof of that derivation: every code either
    /// direction ledger actually contains is, by construction, a member of
    /// its own declared profile — so the derived value renders `true` for
    /// every entry in these two static ledgers — and the rendered JSON
    /// reflects it.
    #[test]
    fn every_recorded_loss_is_intentional() {
        for entry in rdf_to_gts_loss_ledger().entries() {
            assert!(
                profile_for(&entry.from, &entry.to).contains(entry.code.as_ref()),
                "{} not in its own declared profile",
                entry.code
            );
        }
        for entry in gts_to_rdf_loss_ledger().entries() {
            assert!(
                profile_for(&entry.from, &entry.to).contains(entry.code.as_ref()),
                "{} not in its own declared profile",
                entry.code
            );
        }
        // And the rendered JSON must reflect the derivation: every entry in
        // the combined RDF<->GTS matrix renders `"intentional": true`.
        let json = rdf_gts_loss_matrix_json();
        assert_eq!(
            json.matches("\"intentional\": true").count(),
            EXPECTED_CODES.len(),
            "every in-profile code must render intentional: true: {json}"
        );
        assert_eq!(
            json.matches("\"intentional\": false").count(),
            0,
            "no code in these static ledgers is out-of-profile: {json}"
        );
    }

    /// The falsifiable-teeth half of the derivation: an entry whose code is
    /// deliberately OUTSIDE its own `(from, to)` profile must render
    /// `"intentional": false`. Driving this through the real production
    /// `render`/`rdf_gts_loss_matrix_json` path would require inventing a
    /// bogus static contract entry (there is no natural out-of-profile
    /// contract entry — that is the point of the registry), so this exercises
    /// the render helper directly with a synthetic runtime entry instead,
    /// mirroring `check_ledger_sound_flags_out_of_profile_code` below.
    #[test]
    fn render_computes_intentional_false_for_out_of_profile_code() {
        let entry = LossEntry {
            code: Cow::Borrowed("not-a-real-code"),
            from: Cow::Borrowed("shacl"),
            to: Cow::Borrowed("json-schema"),
            note: Cow::Borrowed("synthetic entry for the intentional-derivation test"),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        };
        let json = render(&[entry], false);
        assert!(
            json.contains("\"intentional\": false"),
            "an out-of-profile code must render intentional: false: {json}"
        );
    }

    #[test]
    fn directions_are_correct() {
        for entry in rdf_to_gts_loss_ledger().entries() {
            assert_eq!(entry.from, "rdf-1.2-dataset");
            assert_eq!(entry.to, "gts");
        }
        for entry in gts_to_rdf_loss_ledger().entries() {
            assert_eq!(entry.from, "gts");
            assert_eq!(entry.to, "rdf-1.2-dataset");
        }
    }

    #[test]
    fn is_empty_reflects_contents() {
        assert!(!rdf_to_gts_loss_ledger().is_empty());
        assert!(!gts_to_rdf_loss_ledger().is_empty());
        assert!(LossLedger::default().is_empty());
        assert!(LossLedger::contract(vec![]).is_empty());
        assert!(LossLedger::new().is_empty());
    }

    #[test]
    fn json_is_structurally_valid() {
        let json = rdf_gts_loss_matrix_json();
        // Deterministic shape: a JSON array with a trailing newline.
        assert!(json.starts_with("[\n"));
        assert!(json.ends_with("]\n"));
        // One object per intentional code, with each field key present once.
        assert_eq!(json.matches("\"code\":").count(), EXPECTED_CODES.len());
        assert_eq!(
            json.matches("\"intentional\": true").count(),
            EXPECTED_CODES.len()
        );
        for code in EXPECTED_CODES {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "missing {code}"
            );
        }
        // Sorted-by-code: codes appear in ascending order in the rendered text.
        let mut last = 0usize;
        for code in EXPECTED_CODES {
            let at = json.find(code).expect("code present");
            assert!(at >= last, "codes not sorted: {code}");
            last = at;
        }
    }

    #[test]
    fn json_escapes_control_characters() {
        let mut s = String::new();
        escape_json_into(&mut s, "a\"b\\c\nd\te\u{01}");
        assert_eq!(s, "a\\\"b\\\\c\\nd\\te\\u0001");
    }

    /// The ledger's spelling, pinned: `\b` and `\f` short, DEL and the C1
    /// controls raw, non-ASCII and `/` as themselves.
    #[test]
    fn json_escape_spelling_is_pinned() {
        let mut s = String::new();
        escape_json_into(&mut s, "\u{8}\u{c}\u{1f}\u{7f}\u{85}/caf\u{e9}\u{2028}");
        assert_eq!(s, "\\b\\f\\u001f\u{7f}\u{85}/caf\u{e9}\u{2028}");
    }

    /// Drift gate: the committed artifact must byte-equal the freshly rendered
    /// matrix. Regenerate `generated/rdf-loss-matrix.json` when the ledger
    /// changes.
    #[test]
    fn generated_artifact_has_not_drifted() {
        let path = purrdf_testkit::paths::workspace_root!().join("generated/rdf-loss-matrix.json");
        let committed = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert_eq!(
            committed,
            rdf_gts_loss_matrix_json(),
            "generated/rdf-loss-matrix.json is stale; regenerate it from rdf_gts_loss_matrix_json()"
        );
    }

    #[test]
    fn loss_matrix_json_deterministic() {
        assert_eq!(loss_matrix_json(), loss_matrix_json());
    }

    #[test]
    fn transcode_matrix_has_not_drifted() {
        let path =
            purrdf_testkit::paths::workspace_root!().join("generated/transcode-loss-matrix.json");
        let on_disk = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("generated file missing: {}", path.display()));
        assert_eq!(
            on_disk,
            loss_matrix_json(),
            "transcode-loss-matrix.json has drifted"
        );
    }

    /// The registry matrix is backed by the same enumerable registry as
    /// [`profile_for`] (via [`registry_entries`]), so it must enumerate the
    /// non-syntax `("shacl", "json-schema")` shapes pair too — not just the
    /// syntax/projection codec pairs.
    #[test]
    fn transcode_matrix_includes_shacl_json_schema_pair() {
        let json = loss_matrix_json();
        assert!(
            json.contains("\"from\": \"shacl\""),
            "transcode-loss-matrix.json must include the shacl->json-schema pair"
        );
        assert!(json.contains("\"to\": \"json-schema\""));
        for (code, _) in SHACL_JSON_SCHEMA_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing shapes-profile code `{code}`"
            );
        }
    }

    #[test]
    fn transcode_matrix_includes_json_schema_pydantic_pair() {
        let json = loss_matrix_json();
        assert!(json.contains("\"from\": \"json-schema\""));
        assert!(json.contains("\"to\": \"pydantic-v2\""));
        for (code, _) in JSON_SCHEMA_PYDANTIC_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing Pydantic-profile code `{code}`"
            );
        }
    }

    #[test]
    fn transcode_matrix_includes_json_schema_linkml_pair() {
        let json = loss_matrix_json();
        assert!(json.contains("\"from\": \"json-schema\""));
        assert!(json.contains("\"to\": \"linkml-1.11\""));
        for (code, _) in JSON_SCHEMA_LINKML_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing LinkML-profile code `{code}`"
            );
        }
    }

    #[test]
    fn transcode_matrix_includes_json_schema_typescript_pair() {
        let json = loss_matrix_json();
        assert!(json.contains("\"from\": \"json-schema\""));
        assert!(json.contains("\"to\": \"typescript-7.0\""));
        for (code, _) in JSON_SCHEMA_TYPESCRIPT_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing TypeScript-profile code `{code}`"
            );
        }
    }

    #[test]
    fn transcode_matrix_includes_json_schema_graphql_pair() {
        let json = loss_matrix_json();
        assert!(json.contains("\"from\": \"json-schema\""));
        assert!(json.contains("\"to\": \"graphql-september-2025\""));
        for (code, _) in JSON_SCHEMA_GRAPHQL_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing GraphQL-profile code `{code}`"
            );
        }
    }

    #[test]
    fn transcode_matrix_includes_every_schema_shacl_pair() {
        let json = loss_matrix_json();
        for source in SCHEMA_IMPORT_CODECS {
            assert!(
                json.contains(&format!("\"from\": \"{source}\"")),
                "transcode-loss-matrix.json missing {source}->shacl source"
            );
        }
        assert!(json.contains("\"to\": \"shacl\""));
        for (code, _) in SCHEMA_SHACL_PROFILE {
            assert!(
                json.contains(&format!("\"code\": \"{code}\"")),
                "transcode-loss-matrix.json missing schema-import code `{code}`"
            );
        }
    }

    #[test]
    fn graph_and_tabular_projection_contracts_are_closed_and_registered() {
        let contracts = [
            (
                "rdf-1.2-dataset",
                "lpg",
                rdf_to_lpg_loss_ledger(),
                RDF_LPG_PROFILE,
            ),
            (
                "lpg",
                "rdf-1.2-dataset",
                lpg_to_rdf_loss_ledger(),
                LPG_RDF_PROFILE,
            ),
            (
                "rdf-1.2-dataset",
                "obo-graphs-0.3.2",
                rdf_to_obo_graphs_loss_ledger(),
                RDF_OBO_GRAPHS_PROFILE,
            ),
            (
                "rdf-1.2-dataset",
                "skos",
                rdf_to_skos_loss_ledger(),
                RDF_SKOS_PROFILE,
            ),
            (
                "rdf-1.2-dataset",
                "csvw-terms",
                rdf_to_csvw_terms_loss_ledger(),
                RDF_CSVW_TERMS_PROFILE,
            ),
        ];

        for (from, to, ledger, declared) in contracts {
            let expected: BTreeSet<&str> = declared.iter().map(|(code, _)| *code).collect();
            assert_eq!(ledger.entries().len(), expected.len());
            assert_eq!(profile_for(from, to), expected);
            for entry in ledger.entries() {
                assert_eq!(entry.from, from);
                assert_eq!(entry.to, to);
                assert_eq!(entry.site, LossSite::Unspecified);
                assert_eq!(entry.subject, LossSubject::Absent);
            }
            assert_ledger_sound(&ledger, from, to);
        }
    }

    #[test]
    fn transcode_matrix_includes_graph_and_tabular_projection_pairs() {
        let json = loss_matrix_json();
        for (from, to, profile) in [
            ("rdf-1.2-dataset", "lpg", RDF_LPG_PROFILE),
            ("lpg", "rdf-1.2-dataset", LPG_RDF_PROFILE),
            (
                "rdf-1.2-dataset",
                "obo-graphs-0.3.2",
                RDF_OBO_GRAPHS_PROFILE,
            ),
            ("rdf-1.2-dataset", "skos", RDF_SKOS_PROFILE),
            ("rdf-1.2-dataset", "csvw-terms", RDF_CSVW_TERMS_PROFILE),
        ] {
            assert!(json.contains(&format!("\"from\": \"{from}\"")));
            assert!(json.contains(&format!("\"to\": \"{to}\"")));
            for (code, _) in profile {
                assert!(
                    json.contains(&format!("\"code\": \"{code}\"")),
                    "transcode matrix missing {from}->{to} code {code}"
                );
            }
        }
    }

    #[test]
    fn research_object_direction_profiles_are_closed_and_registered() {
        for profile in RESEARCH_OBJECT_CODECS {
            for (from, to, ledger, declared) in [
                (
                    "rdf-1.2-dataset",
                    *profile,
                    rdf_to_research_object_loss_ledger(profile),
                    RDF_RESEARCH_OBJECT_PROFILE,
                ),
                (
                    *profile,
                    "rdf-1.2-dataset",
                    research_object_to_rdf_loss_ledger(profile),
                    RESEARCH_OBJECT_RDF_PROFILE,
                ),
            ] {
                let expected: BTreeSet<&str> = declared.iter().map(|(code, _)| *code).collect();
                assert_eq!(profile_for(from, to), expected);
                assert_eq!(ledger.entries().len(), expected.len());
                assert_ledger_sound(&ledger, from, to);
                assert!(registered_pairs().any(|pair| pair == (from, to)));
            }
        }
    }

    #[test]
    fn transcode_matrix_includes_every_research_object_direction() {
        let json = loss_matrix_json();
        for profile in RESEARCH_OBJECT_CODECS {
            assert!(json.contains(&format!(
                "\"from\": \"rdf-1.2-dataset\",\n    \"to\": \"{profile}\""
            )));
            assert!(json.contains(&format!(
                "\"from\": \"{profile}\",\n    \"to\": \"rdf-1.2-dataset\""
            )));
        }
    }

    #[test]
    fn pair_loss_identity_is_empty() {
        assert!(pair_loss_ledger("turtle", "turtle").is_empty());
        assert!(pair_loss_ledger("gts", "gts").is_empty());
    }

    #[test]
    fn pair_loss_known_lossy_pairs() {
        let trig_to_turtle = pair_loss_ledger("trig", "turtle");
        assert!(
            trig_to_turtle
                .entries()
                .iter()
                .any(|e| e.code == "named-graph-dropped")
        );

        let nquads_to_rdfxml = pair_loss_ledger("nquads", "rdfxml");
        assert!(
            nquads_to_rdfxml
                .entries()
                .iter()
                .any(|e| e.code == "named-graph-dropped")
        );
        assert!(
            nquads_to_rdfxml
                .entries()
                .iter()
                .any(|e| e.code == "rdf12-star-unrepresentable")
        );

        // HexTuples is a registered syntax codec: quad-capable, star-incapable.
        let nquads_to_hextuples = pair_loss_ledger("nquads", "hextuples");
        assert!(
            nquads_to_hextuples
                .entries()
                .iter()
                .any(|e| e.code == "rdf12-star-unrepresentable")
        );
        assert!(
            !nquads_to_hextuples
                .entries()
                .iter()
                .any(|e| e.code == "named-graph-dropped")
        );

        let turtle_to_jsonld = pair_loss_ledger("turtle", "jsonld");
        assert!(
            turtle_to_jsonld
                .entries()
                .iter()
                .any(|e| e.code == "rdf12-star-jsonld-rejected")
        );
    }

    #[test]
    #[should_panic(expected = "projection")]
    fn pair_loss_panics_on_projection_source() {
        let _ = pair_loss_ledger("owl-dl", "turtle");
    }

    #[test]
    fn rdf_gts_loss_matrix_json_is_deterministic_across_calls() {
        assert_eq!(rdf_gts_loss_matrix_json(), rdf_gts_loss_matrix_json());
    }

    /// The enumerator's completeness: the set of `(from, to)` pairs
    /// [`loss_matrix_json`] renders must equal `registered_pairs()` exactly —
    /// this is the executable proof that `loss_matrix_json()` enumerates
    /// precisely the registered pairs, no more and no fewer.
    #[test]
    fn loss_matrix_json_pairs_match_registered_pairs() {
        let json = loss_matrix_json();
        let mut rendered_pairs: BTreeSet<(String, String)> = BTreeSet::new();
        let mut lines = json.lines();
        while let Some(line) = lines.next() {
            if line.trim() != "{" {
                continue;
            }
            let mut from = None;
            let mut to = None;
            for field_line in lines.by_ref() {
                let trimmed = field_line.trim().trim_end_matches(',');
                if let Some(v) = trimmed.strip_prefix("\"from\": \"") {
                    from = Some(v.trim_end_matches('"').to_owned());
                } else if let Some(v) = trimmed.strip_prefix("\"to\": \"") {
                    to = Some(v.trim_end_matches('"').to_owned());
                }
                if trimmed == "}" {
                    break;
                }
            }
            rendered_pairs.insert((
                from.expect("every row has a `from` field"),
                to.expect("every row has a `to` field"),
            ));
        }

        let expected_pairs: BTreeSet<(String, String)> = registered_pairs()
            .map(|(from, to)| (from.to_owned(), to.to_owned()))
            .collect();

        assert_eq!(
            rendered_pairs, expected_pairs,
            "loss_matrix_json() must enumerate exactly registered_pairs()"
        );
    }

    #[test]
    fn runtime_ledger_renders_typed_occurrence_members() {
        let mut ledger = LossLedger::new();
        assert!(ledger.is_empty());

        ledger.record(LossEntry {
            code: Cow::Owned("runtime-code-1".to_owned()),
            from: Cow::Owned("some-runtime-from".to_owned()),
            to: Cow::Owned("some-runtime-to".to_owned()),
            note: Cow::Owned("a runtime-recorded loss, owned end to end".to_owned()),
            site: LossSite::Stage {
                name: "shapes:compile".to_owned(),
            },
            subject: LossSubject::Term(LossTerm::Literal {
                lexical: "cat".to_owned(),
                datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString".to_owned(),
                language: Some("en".to_owned()),
                direction: None,
            }),
            detail: vec![LossDetail::count("rows", 3)],
        });
        assert!(!ledger.is_empty());
        let mut ordered = ledger.clone();
        let mut tied = ledger.entries()[0].clone();
        tied.note = Cow::Borrowed("a separate occurrence");
        ordered.record(tied.clone());
        let mut later = tied.clone();
        later.code = Cow::Borrowed("z-last");
        ordered.record(later.clone());
        let mut shifted = LossLedger::new();
        shifted.record(later);
        shifted.record(ledger.entries()[0].clone());
        shifted.record(tied);
        assert_eq!(ordered.first_difference(&shifted).unwrap(), None);
        shifted.entries.swap(1, 2);
        let delta = ordered.first_difference(&shifted).unwrap().unwrap();
        drop(shifted);
        assert_eq!(delta.index, 0);
        assert_eq!(delta.expected.as_deref(), Some(&ordered.entries()[0]));
        assert_eq!(delta.actual.as_deref(), Some(&ordered.entries()[1]));

        let rendered = ledger.render_json();
        assert_eq!(
            rendered,
            ledger.render_json(),
            "render must be deterministic"
        );
        assert!(rendered.contains("\"schema_version\": 2"), "{rendered}");
        assert!(
            rendered.contains("\"site\": {\"kind\": \"stage\", \"name\": \"shapes:compile\"}"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"lexical\": \"cat\"") && rendered.contains("\"language\": \"en\""),
            "a literal subject keeps its datatype and language: {rendered}"
        );
        assert!(
            rendered.contains("{\"kind\": \"detail\", \"name\": \"rows\", \"value\": {\"kind\": \"count\", \"count\": 3}}"),
            "{rendered}"
        );
    }

    /// The runtime ledger's JSON shape is a public contract: every site, subject,
    /// term, graph and detail variant renders as a `kind`-tagged object, byte for
    /// byte. A change to any member name or nesting fails here.
    #[test]
    fn runtime_ledger_json_shape_is_pinned_for_every_occurrence_variant() {
        let entry = |code: &str, site, subject, detail| LossEntry {
            code: Cow::Owned(code.to_owned()),
            from: Cow::Borrowed("f"),
            to: Cow::Borrowed("t"),
            note: Cow::Borrowed("n"),
            site,
            subject,
            detail,
        };
        let mut ledger = LossLedger::new();
        ledger.record(entry(
            "a",
            LossSite::Document {
                path: Some("x.ttl".to_owned()),
                line: Some(3),
                column: None,
            },
            LossSubject::Term(LossTerm::Literal {
                lexical: "c\"a\u{1}t".to_owned(),
                datatype: "http://example.org/dt".to_owned(),
                language: Some("en".to_owned()),
                direction: Some(crate::RdfTextDirection::Rtl),
            }),
            vec![LossDetail::count("rows", 3)],
        ));
        ledger.record(entry(
            "b",
            LossSite::Gts {
                segment: Some(1),
                frame: Some(2),
                term: None,
                quad: None,
                reifier: None,
            },
            LossSubject::Row {
                kind: "quad".to_owned(),
                digest: [0xab; 32],
            },
            vec![LossDetail::identifier("head", "h1")],
        ));
        ledger.record(entry(
            "c",
            LossSite::Stage {
                name: "s".to_owned(),
            },
            LossSubject::Pointer(vec!["$defs".to_owned(), "a/b".to_owned()]),
            vec![LossDetail::term(
                "t",
                LossTerm::Triple {
                    subject: Box::new(LossTerm::Iri("s".to_owned())),
                    predicate: Box::new(LossTerm::Iri("p".to_owned())),
                    object: Box::new(LossTerm::Blank {
                        label: "b".to_owned(),
                        scope: Some("0".to_owned()),
                    }),
                },
            )],
        ));
        ledger.record(entry(
            "d",
            LossSite::Unspecified,
            LossSubject::Graph(LossGraphName::Blank {
                label: "g".to_owned(),
                scope: None,
            }),
            vec![
                LossDetail::graph("g", LossGraphName::Default),
                LossDetail::term("i", LossTerm::Indexed(7)),
            ],
        ));
        ledger.record(entry(
            "e",
            LossSite::Unspecified,
            LossSubject::Resource {
                kind: "node".to_owned(),
                identifier: "n1".to_owned(),
            },
            Vec::new(),
        ));
        ledger.record(entry(
            "f",
            LossSite::Unspecified,
            LossSubject::Path(vec![
                LossPathStep::Element {
                    name: "resource".to_owned(),
                    position: 1,
                },
                LossPathStep::Attribute {
                    name: "lang".to_owned(),
                },
            ]),
            Vec::new(),
        ));
        let expected = concat!(
            "{\n  \"schema_version\": 2,\n  \"losses\": [\n",
            "    {\n      \"code\": \"a\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"document\", \"path\": \"x.ttl\", \"line\": 3, \"column\": null},\n",
            "      \"subject\": {\"kind\": \"term\", \"term\": {\"kind\": \"literal\", \"lexical\": \"c\\\"a\\u0001t\", \"datatype\": \"http://example.org/dt\", \"language\": \"en\", \"direction\": \"rtl\"}},\n",
            "      \"detail\": [{\"kind\": \"detail\", \"name\": \"rows\", \"value\": {\"kind\": \"count\", \"count\": 3}}]\n    },\n",
            "    {\n      \"code\": \"b\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"gts\", \"segment\": 1, \"frame\": 2, \"term\": null, \"quad\": null, \"reifier\": null},\n",
            "      \"subject\": {\"kind\": \"row\", \"row_kind\": \"quad\", \"digest\": \"abababababababababababababababababababababababababababababababab\"},\n",
            "      \"detail\": [{\"kind\": \"detail\", \"name\": \"head\", \"value\": {\"kind\": \"identifier\", \"identifier\": \"h1\"}}]\n    },\n",
            "    {\n      \"code\": \"c\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"stage\", \"name\": \"s\"},\n",
            "      \"subject\": {\"kind\": \"pointer\", \"tokens\": [\"$defs\", \"a/b\"]},\n",
            "      \"detail\": [{\"kind\": \"detail\", \"name\": \"t\", \"value\": {\"kind\": \"term\", \"term\": {\"kind\": \"triple\", \"subject\": {\"kind\": \"iri\", \"value\": \"s\"}, \"predicate\": {\"kind\": \"iri\", \"value\": \"p\"}, \"object\": {\"kind\": \"blank\", \"label\": \"b\", \"scope\": \"0\"}}}}]\n    },\n",
            "    {\n      \"code\": \"d\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"unspecified\"},\n",
            "      \"subject\": {\"kind\": \"graph\", \"graph\": {\"kind\": \"blank\", \"label\": \"g\", \"scope\": null}},\n",
            "      \"detail\": [{\"kind\": \"detail\", \"name\": \"g\", \"value\": {\"kind\": \"graph\", \"graph\": {\"kind\": \"default\"}}}, {\"kind\": \"detail\", \"name\": \"i\", \"value\": {\"kind\": \"term\", \"term\": {\"kind\": \"indexed\", \"index\": 7}}}]\n    },\n",
            "    {\n      \"code\": \"e\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"unspecified\"},\n",
            "      \"subject\": {\"kind\": \"resource\", \"resource_kind\": \"node\", \"identifier\": \"n1\"},\n",
            "      \"detail\": []\n    },\n",
            "    {\n      \"code\": \"f\",\n      \"from\": \"f\",\n      \"to\": \"t\",\n      \"intentional\": false,\n      \"note\": \"n\",\n",
            "      \"site\": {\"kind\": \"unspecified\"},\n",
            "      \"subject\": {\"kind\": \"path\", \"steps\": [{\"kind\": \"element\", \"name\": \"resource\", \"position\": 1}, {\"kind\": \"attribute\", \"name\": \"lang\"}]},\n",
            "      \"detail\": []\n    }\n",
            "  ]\n}\n",
        );
        assert_eq!(ledger.render_json(), expected);
    }

    /// RDF 1.2 base direction is part of a literal's identity: two literals
    /// that differ only in direction are distinct subjects, and two that agree
    /// in every part are equal.
    #[test]
    fn a_literal_subject_keeps_its_base_direction() {
        let literal = |direction| LossTerm::Literal {
            lexical: "x".to_owned(),
            datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
            language: Some("en".to_owned()),
            direction,
        };
        let ltr = literal(Some(crate::RdfTextDirection::Ltr));
        let rtl = literal(Some(crate::RdfTextDirection::Rtl));
        assert_ne!(ltr, rtl);
        assert_eq!(ltr, literal(Some(crate::RdfTextDirection::Ltr)));
        assert_ne!(ltr.to_string(), rtl.to_string());
    }

    /// Only a JSON Pointer becomes a pointer subject: text that is not one is
    /// refused rather than stored as a one-token pointer.
    #[test]
    fn a_pointer_subject_is_parsed_from_pointer_text_only() {
        for refused in ["dataset:identifier:x", "a/b", "/a~2b"] {
            let error = LossSubject::parse_pointer(refused).unwrap_err();
            assert_eq!(error.text(), refused);
        }
        assert_eq!(
            LossSubject::parse_pointer("/$defs/a~1b").unwrap(),
            LossSubject::Pointer(vec!["$defs".to_owned(), "a/b".to_owned()])
        );
        assert_eq!(
            LossSubject::parse_pointer("").unwrap(),
            LossSubject::Pointer(Vec::new())
        );
    }

    /// A recorded entry is inspectable through the structured-error protocol,
    /// its subject and details as nested records.
    #[test]
    fn a_loss_entry_is_inspectable_as_structured_data() {
        use purrdf_hash::error::ErrorValue;
        let entry = LossEntry {
            code: Cow::Borrowed("c"),
            from: Cow::Borrowed("f"),
            to: Cow::Borrowed("t"),
            note: Cow::Borrowed("n"),
            site: LossSite::Unspecified,
            subject: LossSubject::Resource {
                kind: "node".to_owned(),
                identifier: "n1".to_owned(),
            },
            detail: vec![LossDetail::count("rows", 4)],
        };
        let captured = purrdf_testkit::error_capture::Capture::read(&entry);
        assert!(matches!(captured.field("code"), ErrorValue::Code("c")));
        assert!(matches!(
            captured.child("subject").field("identifier"),
            ErrorValue::Text("n1")
        ));
    }

    /// Absence is an explicit variant, never an omitted member or a reserved value.
    #[test]
    fn an_entry_without_an_occurrence_renders_explicit_absence() {
        let mut ledger = LossLedger::new();
        ledger.record(LossEntry {
            code: Cow::Borrowed("c"),
            from: Cow::Borrowed("f"),
            to: Cow::Borrowed("t"),
            note: Cow::Borrowed("n"),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        });
        let rendered = ledger.render_json();
        assert!(
            rendered.contains("\"site\": {\"kind\": \"unspecified\"}"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"subject\": {\"kind\": \"absent\"}"),
            "{rendered}"
        );
        assert!(rendered.contains("\"detail\": []"), "{rendered}");
    }

    #[test]
    fn registered_pairs_includes_shacl_json_schema() {
        assert!(
            registered_pairs().any(|(from, to)| from == "shacl" && to == "json-schema"),
            "registered_pairs() must include (\"shacl\", \"json-schema\")"
        );
    }

    #[test]
    fn registered_pairs_includes_json_schema_pydantic() {
        assert!(
            registered_pairs().any(|(from, to)| from == "json-schema" && to == "pydantic-v2"),
            "registered_pairs() must include (\"json-schema\", \"pydantic-v2\")"
        );
    }

    #[test]
    fn registered_pairs_includes_json_schema_linkml() {
        assert!(
            registered_pairs().any(|(from, to)| from == "json-schema" && to == "linkml-1.11"),
            "registered_pairs() must include (\"json-schema\", \"linkml-1.11\")"
        );
    }

    #[test]
    fn registered_pairs_includes_json_schema_typescript() {
        assert!(
            registered_pairs().any(|(from, to)| from == "json-schema" && to == "typescript-7.0"),
            "registered_pairs() must include (\"json-schema\", \"typescript-7.0\")"
        );
    }

    #[test]
    fn registered_pairs_includes_json_schema_graphql() {
        assert!(
            registered_pairs()
                .any(|(from, to)| { from == "json-schema" && to == "graphql-september-2025" })
        );
    }

    /// `registered_pairs()` must yield the SAME ordered sequence across two
    /// independent calls (it is backed by a `BTreeMap`, so this is order, not
    /// merely set-equality) — callers rendering it directly (e.g. a diagnostic
    /// listing) must not observe run-to-run reordering.
    #[test]
    fn registered_pairs_order_is_stable_across_calls() {
        let first: Vec<(&str, &str)> = registered_pairs().collect();
        let second: Vec<(&str, &str)> = registered_pairs().collect();
        assert_eq!(
            first, second,
            "registered_pairs() must return a stable, deterministic order"
        );
        assert!(
            first.contains(&("shacl", "json-schema")),
            "registered_pairs() must include (\"shacl\", \"json-schema\"): {first:?}"
        );
    }

    #[test]
    fn profile_for_shacl_json_schema_includes_sparql() {
        let profile = profile_for("shacl", "json-schema");
        assert!(
            profile.contains("sh:sparql"),
            "profile_for(\"shacl\", \"json-schema\") missing sh:sparql: {profile:?}"
        );
    }

    #[test]
    fn profile_for_json_schema_pydantic_is_closed() {
        let profile = profile_for("json-schema", "pydantic-v2");
        let expected: BTreeSet<&str> = JSON_SCHEMA_PYDANTIC_PROFILE
            .iter()
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(profile, expected);
    }

    #[test]
    fn profile_for_json_schema_linkml_is_closed() {
        let profile = profile_for("json-schema", "linkml-1.11");
        let expected: BTreeSet<&str> = JSON_SCHEMA_LINKML_PROFILE
            .iter()
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(profile, expected);
    }

    #[test]
    fn profile_for_json_schema_typescript_is_closed() {
        let profile = profile_for("json-schema", "typescript-7.0");
        let expected: BTreeSet<&str> = JSON_SCHEMA_TYPESCRIPT_PROFILE
            .iter()
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(profile, expected);
    }

    #[test]
    fn profile_for_json_schema_graphql_is_closed() {
        let profile = profile_for("json-schema", "graphql-september-2025");
        let expected: BTreeSet<&str> = JSON_SCHEMA_GRAPHQL_PROFILE
            .iter()
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(profile, expected);
    }

    #[test]
    fn schema_shacl_profiles_are_closed_and_registered() {
        let expected: BTreeSet<&str> = SCHEMA_SHACL_PROFILE.iter().map(|(code, _)| *code).collect();
        for source in SCHEMA_IMPORT_CODECS {
            let contract = schema_to_shacl_loss_ledger(source);
            let contract_codes = contract
                .entries()
                .iter()
                .map(|entry| entry.code.as_ref())
                .collect::<BTreeSet<_>>();
            assert_eq!(contract_codes, expected, "contract drift for {source}");
            assert_eq!(
                profile_for(source, "shacl"),
                expected,
                "registry drift for {source}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "unknown schema import codec")]
    fn schema_shacl_contract_rejects_unknown_source() {
        let _ = schema_to_shacl_loss_ledger("python-source");
    }

    /// The runtime empty-graph code is registered exactly where it can occur — a source
    /// that writes empty graphs into a target that cannot — and is never a contract
    /// entry, so a conversion of a dataset without declared empty graphs stays clean.
    #[test]
    fn empty_named_graph_code_is_registered_but_never_contracted() {
        for (from, to, expected) in [
            ("trig", "nquads", true),
            ("trig", "hextuples", true),
            ("hextuples", "trig", false),
            ("trig", "turtle", true),
            ("jsonld-star", "gts", true),
            ("yaml-ld-star", "ntriples", true),
            ("trig", "jsonld", false),
            ("nquads", "turtle", false),
            ("turtle", "nquads", false),
        ] {
            assert_eq!(
                profile_for(from, to).contains(LOSS_EMPTY_NAMED_GRAPH_DROPPED),
                expected,
                "profile_for({from:?}, {to:?})"
            );
        }
        for &from in SYNTAX_CODECS {
            for &to in SYNTAX_CODECS.iter().chain(PROJECTION_CODECS) {
                assert!(
                    !pair_loss_ledger(from, to)
                        .entries()
                        .iter()
                        .any(|entry| entry.code == LOSS_EMPTY_NAMED_GRAPH_DROPPED),
                    "pair_loss_ledger({from:?}, {to:?}) must not contract the runtime code"
                );
            }
        }
    }

    #[test]
    fn profile_for_trig_turtle_includes_named_graph_dropped() {
        let profile = profile_for("trig", "turtle");
        assert!(
            profile.contains("named-graph-dropped"),
            "profile_for(\"trig\", \"turtle\") missing named-graph-dropped: {profile:?}"
        );
    }

    #[test]
    fn okf_direction_profiles_are_closed_and_registered() {
        let write_profile = profile_for("rdf-1.2-dataset", "okf");
        assert_eq!(
            write_profile,
            BTreeSet::from([
                "named-graph-dropped",
                "okf-annotation-dropped",
                "okf-non-profile-quad-dropped",
                "okf-reifier-dropped",
            ])
        );
        assert_eq!(
            profile_for("okf", "rdf-1.2-dataset"),
            BTreeSet::from(["okf-navigation-page-dropped"])
        );
        assert!(check_ledger_sound(&rdf_to_okf_loss_ledger(), "rdf-1.2-dataset", "okf").is_ok());
        assert!(check_ledger_sound(&okf_to_rdf_loss_ledger(), "okf", "rdf-1.2-dataset").is_ok());
    }

    /// Build a hand-rolled, owned runtime [`LossEntry`] for the mechanical
    /// helper tests below — no `RdfLocation`, since these tests exercise only
    /// `code`/`from`/`to`, never a subject.
    fn owned_entry(code: &str, from: &str, to: &str) -> LossEntry {
        LossEntry {
            code: Cow::Owned(code.to_owned()),
            from: Cow::Owned(from.to_owned()),
            to: Cow::Owned(to.to_owned()),
            note: Cow::Owned("mechanical test entry".to_owned()),
            site: LossSite::Unspecified,
            subject: LossSubject::Absent,
            detail: Vec::new(),
        }
    }

    #[test]
    fn check_ledger_complete_passes_when_all_expected_codes_present() {
        let mut ledger = LossLedger::new();
        ledger.record(owned_entry("a", "x", "y"));
        ledger.record(owned_entry("b", "x", "y"));
        assert!(check_ledger_complete(&ledger, &["a", "b"]).is_ok());
        // Order/duplicates in the ledger are irrelevant to completeness.
        ledger.record(owned_entry("a", "x", "y"));
        assert!(check_ledger_complete(&ledger, &["b", "a"]).is_ok());
    }

    #[test]
    fn check_ledger_complete_flags_missing_code() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::{Capture, Event};
        let mut ledger = LossLedger::new();
        ledger.record(owned_entry("a", "x", "y"));
        let err = check_ledger_complete(&ledger, &["c", "a", "b", "b"])
            .expect_err("codes were never recorded");
        drop(ledger);
        let retained = err.clone();
        drop(err);
        assert_eq!(retained.missing(), ["b", "c"]);
        assert_eq!(retained.unexpected(), &[] as &[String]);
        assert_eq!(
            retained.to_string(),
            "loss ledger incomplete: expected code(s) [\"b\", \"c\"] were never recorded"
        );
        let fields = Capture::read(&retained);
        assert_eq!(fields.code, "loss-ledger-incomplete");
        assert!(matches!(
            fields.events.as_slice(),
            [
                Event::BeginList(Some("missing"), 2),
                Event::Value(None, ErrorValue::Code("b")),
                Event::Value(None, ErrorValue::Code("c")),
                Event::EndList,
                Event::BeginList(Some("unexpected"), 0),
                Event::EndList,
            ]
        ));
    }

    #[test]
    fn check_ledger_complete_flags_unexpected_extra_code() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::{Capture, Event};
        // The other incompleteness direction: `ledger` recorded a real code
        // that the caller's `expected_codes` never declared — a silently
        // drifted contract, not merely a silently dropped construct.
        let mut ledger = LossLedger::new();
        ledger.record(owned_entry("a", "x", "y"));
        ledger.record(owned_entry("b", "x", "y"));
        let err = check_ledger_complete(&ledger, &["a"])
            .expect_err("code `b` was recorded but not declared in expected_codes");
        assert!(
            err.to_string().contains('b'),
            "error must name the unexpected code: {err}"
        );
        assert_eq!(err.unexpected(), ["b"]);
        let both = check_ledger_complete(&ledger, &["c", "c"]).unwrap_err();
        drop(ledger);
        assert_eq!(both.missing(), ["c"]);
        assert_eq!(both.unexpected(), ["a", "b"]);
        assert_eq!(
            both.to_string(),
            "loss ledger incomplete: expected code(s) [\"c\"] were never recorded; ledger recorded unexpected code(s) [\"a\", \"b\"] not in expected_codes"
        );
        let fields = Capture::read(&both);
        assert!(matches!(
            fields.events.as_slice(),
            [
                Event::BeginList(Some("missing"), 1),
                Event::Value(None, ErrorValue::Code("c")),
                Event::EndList,
                Event::BeginList(Some("unexpected"), 2),
                Event::Value(None, ErrorValue::Code("a")),
                Event::Value(None, ErrorValue::Code("b")),
                Event::EndList,
            ]
        ));
    }

    #[test]
    #[should_panic(expected = "b")]
    fn assert_ledger_complete_panics_on_missing_code() {
        let ledger = LossLedger::new();
        assert_ledger_complete(&ledger, &["a", "b"]);
    }

    #[test]
    fn check_ledger_sound_passes_for_a_known_contract_ledger() {
        // Every code the real rdf-1.2-dataset -> gts contract ledger records is,
        // by construction, in its own declared profile.
        let ledger = rdf_to_gts_loss_ledger();
        assert!(check_ledger_sound(&ledger, "rdf-1.2-dataset", "gts").is_ok());
    }

    /// Soundness RED case: a ledger carrying a code OUTSIDE the declared
    /// `("shacl", "json-schema")` profile must be flagged by name. No real
    /// `purrdf_shapes::json_schema::compile` path produces an out-of-profile
    /// code — that is the point of soundness — so this is a hand-built ledger.
    #[test]
    fn check_ledger_sound_flags_out_of_profile_code() {
        let mut ledger = LossLedger::new();
        ledger.record(owned_entry("not-a-real-code", "shacl", "json-schema"));
        let err = check_ledger_sound(&ledger, "shacl", "json-schema")
            .expect_err("`not-a-real-code` is outside the declared profile");
        assert!(
            err.to_string().contains("not-a-real-code"),
            "error must name the offending code: {err}"
        );
    }

    #[test]
    #[should_panic(expected = "not-a-real-code")]
    fn assert_ledger_sound_panics_on_out_of_profile_code() {
        let mut ledger = LossLedger::new();
        ledger.record(owned_entry("not-a-real-code", "shacl", "json-schema"));
        assert_ledger_sound(&ledger, "shacl", "json-schema");
    }
}
