// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The canonical document path's stop checkpoints and provider reservations.
//!
//! A canonical document is a stored content identity, and a caller meters it
//! through two things this file pins from the public surface: how often the
//! caller's stop signal is polled, and the largest reservation each admission
//! account ever asks its provider for. Every row is frozen against what the
//! canonical labelling engine produced: the poll count and the phase boundary
//! must not move, and a reservation may only shrink. A change to the labelled
//! set itself, such as the lowering of nested triple terms, re-freezes the
//! rows of the fixtures it affects, with an entry in the changelog that says
//! why each moved.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use purrdf_hash::hex::Digest32;

use purrdf_core::ir::canon::CanonError;
use purrdf_core::rdfc12::{
    self, CanonFamily, CanonHash, CanonPresentation, CanonRequest, PreparedCanon,
    PreparedCanonError, PreparedRefusal, RDFC_V2_CORPUS_POLICY, prepare_canon_view,
    try_blake3_prepared_view, try_canonicalize_prepared_view, try_digest_prepared_view,
    try_lines_digest_prepared_view,
};
use purrdf_core::{
    BlankScope, CANON_CORPUS_POLICY, CanonOutput, CanonPhase, CanonSelection,
    CanonicalizationControl, ContentDigest, ContentIdentified, DatasetView, FallibleDatasetView,
    GraphMatch, OwnedWorkspaceReservation, QuadIds, RdfDataset, RdfDatasetBuilder, RdfLiteral,
    RdfStoreCapabilities, RdfTextDirection, SearchConfiguration, StopSignal, TermId, TermRef,
    TermValue, ViewCanonError, ViewOperationStatus, WorkspaceReservation,
    try_canonical_digest_checked_view, try_canonical_digest_view, try_canonicalize_checked_view,
    try_canonicalize_digest_view, try_canonicalize_view, try_graph_digest_view,
};

/// A control under the labelling's corpus policy with no stop signal.
macro_rules! lines_control {
    () => {
        CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
    };
}

const GRAPH: &str = "https://example.org/g/1";
const LIST: &str = "http://w3id.org/awslabs/neptune/SPARQL-CDTs/List";

/// The statement-free fixture: IRIs only, half the lines in named graphs.
fn blank_free() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let preds: Vec<_> = (0..4)
        .map(|k| b.intern_iri(&format!("https://example.org/p/{k}")).unwrap())
        .collect();
    let graphs: Vec<_> = (0..3)
        .map(|k| b.intern_iri(&format!("https://example.org/g/{k}")).unwrap())
        .collect();
    for i in 0..60 {
        let s = b
            .intern_iri(&format!("https://example.org/s/{i:04}"))
            .unwrap();
        let o = b
            .intern_iri(&format!("https://example.org/o/{i:04}"))
            .unwrap();
        let g = (i % 2 == 1).then(|| graphs[(i / 2) % 3]);
        b.push_quad(s, preds[i % 4], o, g).unwrap();
    }
    b.freeze().unwrap()
}

/// Blank reifiers with three annotations each; every blank differs at first degree.
fn reifier() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let preds: Vec<_> = (0..3)
        .map(|k| b.intern_iri(&format!("https://example.org/q/{k}")).unwrap())
        .collect();
    let notes: Vec<_> = (0..3)
        .map(|k| b.intern_iri(&format!("https://example.org/a/{k}")).unwrap())
        .collect();
    for j in 0..14 {
        let r = b
            .intern_blank(&format!("st{j}"), BlankScope::DEFAULT)
            .unwrap();
        let s = b
            .intern_iri(&format!("https://example.org/r/{j:03}/s"))
            .unwrap();
        let o = b
            .intern_iri(&format!("https://example.org/r/{j:03}/o"))
            .unwrap();
        let t = b.intern_triple(s, preds[j % 3], o).unwrap();
        b.push_reifier_in_graph(r, t, None).unwrap();
        let v0 = b
            .intern_iri(&format!("https://example.org/v/{j:03}"))
            .unwrap();
        let v1 = b
            .intern_literal(RdfLiteral::simple(format!("value {j} \"q\" \\ s")))
            .unwrap();
        let v2 = b
            .intern_literal(RdfLiteral::language_tagged(format!("label {j}"), "en"))
            .unwrap();
        for (k, v) in [v0, v1, v2].into_iter().enumerate() {
            b.push_annotation_in_graph(r, notes[k], v, None).unwrap();
        }
    }
    b.freeze().unwrap()
}

/// Nested triple terms, more than ten blanks, a blank graph, a composite literal
/// that embeds blank labels, and the language, direction and datatype set.
fn mixed() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let q = b.intern_iri("https://example.org/q").unwrap();
    let s = b.intern_iri("https://example.org/s").unwrap();
    let blanks: Vec<_> = (0..12)
        .map(|k| {
            b.intern_blank(&format!("b{k}"), BlankScope::DEFAULT)
                .unwrap()
        })
        .collect();
    let t1 = b.intern_triple(s, p, blanks[0]).unwrap();
    let t2 = b.intern_triple(blanks[1], q, t1).unwrap();
    let t3 = b.intern_triple(blanks[2], p, t2).unwrap();
    b.push_quad(s, p, t3, None).unwrap();
    b.push_quad(blanks[3], q, t2, Some(blanks[4])).unwrap();
    for (k, pair) in blanks.windows(2).enumerate() {
        b.push_quad(pair[0], if k % 2 == 0 { p } else { q }, pair[1], None)
            .unwrap();
    }
    let lits = [
        RdfLiteral::simple("plain"),
        RdfLiteral::simple("tab\t quote\" back\\ nl\n"),
        RdfLiteral::simple(""),
        RdfLiteral::language_tagged("hello", "en-us"),
        RdfLiteral::typed("42", "http://www.w3.org/2001/XMLSchema#integer"),
        RdfLiteral {
            lexical_form: "dir".to_owned(),
            datatype: None,
            language: Some("ar".to_owned()),
            direction: Some(RdfTextDirection::Rtl),
        },
        RdfLiteral::typed("[_:b3, 1, _:b5]", LIST),
        RdfLiteral::typed(
            "{\"k\": _:b7}",
            "http://w3id.org/awslabs/neptune/SPARQL-CDTs/Map",
        ),
    ];
    for (k, lit) in lits.into_iter().enumerate() {
        let o = b.intern_literal(lit).unwrap();
        b.push_quad(blanks[5 + k % 6], p, o, (k % 3 == 0).then_some(blanks[11]))
            .unwrap();
    }
    b.freeze().unwrap()
}

fn fixtures() -> [(&'static str, Arc<RdfDataset>); 3] {
    [
        ("blank_free", blank_free()),
        ("reifier", reifier()),
        ("mixed", mixed()),
    ]
}

/// One admission account as a provider sees it: the largest reservation it was
/// asked for, and a ceiling above which it refuses.
#[derive(Debug)]
struct Account {
    max: AtomicU64,
    live: AtomicU64,
    limit: u64,
    shared: bool,
    /// The number of growth requests received, counted from one.
    growths: AtomicU64,
    /// Refuse the growth request with this number; zero refuses none.
    refuse_growth: AtomicU64,
    /// The largest size a reservation still held when it was dropped.
    residual: AtomicU64,
    /// The number of shrink requests received, counted from one.
    shrinks: AtomicU64,
    /// Refuse the shrink request with this number; zero refuses none.
    refuse_shrink: AtomicU64,
}

impl Account {
    fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            max: AtomicU64::new(0),
            live: AtomicU64::new(0),
            limit,
            shared: false,
            growths: AtomicU64::new(0),
            refuse_growth: AtomicU64::new(0),
            residual: AtomicU64::new(0),
            shrinks: AtomicU64::new(0),
            refuse_shrink: AtomicU64::new(0),
        })
    }
    fn max(&self) -> u64 {
        self.max.load(Ordering::Relaxed)
    }
    /// What the provider holds for reservations that are still alive.
    fn live(&self) -> u64 {
        self.live.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Refused(u64);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the provider refused a reservation of {} bytes", self.0)
    }
}
impl std::error::Error for Refused {}

struct Reservation {
    account: Arc<Account>,
    bytes: u64,
    observe: Option<Arc<OwnedGrowth>>,
}

struct OwnedGrowth {
    scratch: Arc<Account>,
    changes: Mutex<Vec<(u64, u64)>>,
}

impl Reservation {
    fn new(account: &Arc<Account>) -> Self {
        Self {
            account: Arc::clone(account),
            bytes: 0,
            observe: None,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.account
            .residual
            .fetch_max(self.bytes, Ordering::Relaxed);
        self.account.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl WorkspaceReservation for Reservation {
    type Error = Refused;
    fn resize(&mut self, bytes: u64) -> Result<(), Refused> {
        let requested = if self.account.shared {
            self.account.live.load(Ordering::Relaxed) - self.bytes + bytes
        } else {
            bytes
        };
        if requested > self.account.limit {
            return Err(Refused(requested));
        }
        if bytes > self.bytes {
            let growth = self.account.growths.fetch_add(1, Ordering::Relaxed) + 1;
            if growth == self.account.refuse_growth.load(Ordering::Relaxed) {
                return Err(Refused(requested));
            }
        }
        if bytes < self.bytes {
            let shrink = self.account.shrinks.fetch_add(1, Ordering::Relaxed) + 1;
            if shrink == self.account.refuse_shrink.load(Ordering::Relaxed) {
                return Err(Refused(requested));
            }
        }
        if bytes > self.bytes
            && let Some(trace) = &self.observe
        {
            trace.changes.lock().unwrap().push((
                bytes - self.bytes,
                trace.scratch.live.load(Ordering::Relaxed),
            ));
        }
        self.account.max.fetch_max(requested, Ordering::Relaxed);
        if bytes >= self.bytes {
            self.account
                .live
                .fetch_add(bytes - self.bytes, Ordering::Relaxed);
        } else {
            self.account
                .live
                .fetch_sub(self.bytes - bytes, Ordering::Relaxed);
        }
        self.bytes = bytes;
        Ok(())
    }
}

/// A frozen dataset that reports every reservation its callers make.
struct Recording {
    inner: Arc<RdfDataset>,
    scratch: Arc<Account>,
    owned: Arc<Account>,
    scratch_at_owned_open: AtomicU64,
    owned_growth: Option<Arc<OwnedGrowth>>,
    has_owned: bool,
    /// The dataset whose content identity this view reports, if any.
    identity_of: Option<Arc<RdfDataset>>,
    /// A term that stops reading as it did, if any.
    flicker: Option<Flicker>,
}

/// How a read of a term turns hostile.
#[derive(Clone, Copy, Debug)]
enum Hostile {
    /// The term reads as a blank node.
    Blank,
    /// The term is refused and the failure is latched on the view.
    Unresolvable,
    /// A literal reads with this lexical form in place of its own.
    Lexical(&'static str),
}

/// A term whose reads from the `after`th on are hostile.
#[derive(Debug)]
struct Flicker {
    target: TermId,
    mode: Hostile,
    after: usize,
    reads: AtomicUsize,
    /// Set by the first refused read, as the view contract requires.
    latched: AtomicBool,
    /// Whether the view reports its latched failure only once.
    forgets: bool,
}

impl Recording {
    fn with_shared_limit(inner: &Arc<RdfDataset>, limit: u64) -> Self {
        let mut view = Self::new(inner, limit, limit);
        Arc::get_mut(&mut view.scratch).unwrap().shared = true;
        view.owned = Arc::clone(&view.scratch);
        view
    }

    fn new(inner: &Arc<RdfDataset>, scratch_limit: u64, owned_limit: u64) -> Self {
        Self {
            inner: Arc::clone(inner),
            scratch: Account::new(scratch_limit),
            owned: Account::new(owned_limit),
            scratch_at_owned_open: AtomicU64::new(0),
            owned_growth: None,
            has_owned: true,
            identity_of: None,
            flicker: None,
        }
    }

    /// The same view reporting its own dataset's content identity.
    fn identified(self) -> Self {
        let own = Arc::clone(&self.inner);
        self.claiming(&own)
    }

    /// The same view reporting the content identity of `other`, whatever it holds.
    fn claiming(mut self, other: &Arc<RdfDataset>) -> Self {
        self.identity_of = Some(Arc::clone(other));
        self
    }
}

impl Recording {
    fn without_owned(inner: &Arc<RdfDataset>) -> Self {
        let mut view = Self::new(inner, u64::MAX, u64::MAX);
        view.has_owned = false;
        view
    }
}

impl DatasetView for Recording {
    type Id = TermId;
    type ReadError = Refused;
    type TermGuard<'a> = TermRef<'a, TermId>;
    type ProbePlan = ();

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.inner.quads()
    }
    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.inner.reifier_quads()
    }
    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.inner.annotation_quads()
    }
    fn resolve(&self, id: TermId) -> Result<TermRef<'_, TermId>, Refused> {
        if let Some(flicker) = &self.flicker
            && flicker.target == id
            && flicker.reads.fetch_add(1, Ordering::Relaxed) >= flicker.after
        {
            return match flicker.mode {
                Hostile::Blank => Ok(TermRef::Blank {
                    label: "ghost",
                    scope: BlankScope::DEFAULT,
                }),
                Hostile::Unresolvable => {
                    flicker.latched.store(true, Ordering::Relaxed);
                    Err(Refused(0))
                }
                Hostile::Lexical(text) => match self.inner.as_ref().resolve(id) {
                    TermRef::Literal {
                        datatype,
                        language,
                        direction,
                        ..
                    } => Ok(TermRef::Literal {
                        lexical: text,
                        datatype,
                        language,
                        direction,
                    }),
                    other => Ok(other),
                },
            };
        }
        Ok(self.inner.as_ref().resolve(id))
    }
    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<TermId>, Refused> {
        Ok(self.inner.as_ref().term_id_by_value(value))
    }
    fn read_error(&self) -> Option<Refused> {
        let flicker = self.flicker.as_ref()?;
        // A view that forgets reports its failure once, which breaks the contract
        // that a latched failure is sticky.
        let latched = if flicker.forgets {
            flicker.latched.swap(false, Ordering::Relaxed)
        } else {
            flicker.latched.load(Ordering::Relaxed)
        };
        latched.then_some(Refused(0))
    }
    fn capabilities(&self) -> RdfStoreCapabilities {
        self.inner.capabilities()
    }
    fn probe_plan(&self, _: bool, _: bool, _: bool, _: GraphMatch) {}
    fn quads_for_pattern_with_plan(
        &self,
        (): &(),
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.inner.quads_for_pattern(s, p, o, g)
    }
    fn term_count(&self) -> u64 {
        self.inner.term_count()
    }
    fn reserve_workspace(
        &self,
        _: u64,
    ) -> Result<impl WorkspaceReservation<Error = Refused> + '_, Refused> {
        Ok(Reservation::new(&self.scratch))
    }
    fn reserve_owned_workspace(
        &self,
        _: u64,
    ) -> Option<Result<OwnedWorkspaceReservation<Refused>, Refused>> {
        self.has_owned.then(|| {
            self.scratch_at_owned_open
                .store(self.scratch.live.load(Ordering::Relaxed), Ordering::Relaxed);
            let mut reservation = Reservation::new(&self.owned);
            reservation.observe.clone_from(&self.owned_growth);
            Ok(Box::new(reservation) as OwnedWorkspaceReservation<Refused>)
        })
    }
}

impl FallibleDatasetView for Recording {
    type Error = Refused;
    type Evidence = ();
    fn operation_status(&self) -> ViewOperationStatus<Refused, ()> {
        ViewOperationStatus::Ready { evidence: () }
    }
}

/// A view given no dataset to report refuses its identity with `Refused(0)`.
impl ContentIdentified for Recording {
    type IdentityError = Refused;
    fn content_identity(&self) -> Result<Digest32, Refused> {
        let claimed = self.identity_of.as_ref().ok_or(Refused(0))?;
        Ok(claimed.content_identity().unwrap())
    }
}

/// Counts polls, and stops at the `n`th when armed.
#[derive(Debug)]
struct Polls {
    seen: AtomicUsize,
    stop_at: usize,
}

impl Polls {
    const fn counting() -> Self {
        Self {
            seen: AtomicUsize::new(0),
            stop_at: usize::MAX,
        }
    }
    const fn stopping_at(n: usize) -> Self {
        Self {
            seen: AtomicUsize::new(0),
            stop_at: n,
        }
    }
}

impl StopSignal for Polls {
    fn stopped(&self) -> bool {
        self.seen.fetch_add(1, Ordering::Relaxed) + 1 >= self.stop_at
    }
}

/// Every canonical entry that builds the document, and the digest entries over it.
#[derive(Debug, Clone, Copy)]
enum Entry {
    Document,
    CheckedDocument,
    Digest,
    CheckedDigest,
    DocumentAndDigest,
    Graph,
}

const ALL_ENTRIES: [Entry; 6] = [
    Entry::Document,
    Entry::CheckedDocument,
    Entry::Digest,
    Entry::CheckedDigest,
    Entry::DocumentAndDigest,
    Entry::Graph,
];

impl Entry {
    /// Entries that return only a digest, so build no document.
    const fn digest_only(self) -> bool {
        matches!(self, Self::Digest | Self::CheckedDigest | Self::Graph)
    }
}

/// The run's output identity: a digest of the document text, or the digest the
/// entry returns.
fn run(
    entry: Entry,
    view: &Recording,
    control: &mut CanonicalizationControl<'_>,
) -> Result<String, String> {
    let hex = |digest: Digest32| purrdf_hash::hex::encode(digest.as_bytes());
    let text = |nquads: &str| ContentDigest::of(nquads.as_bytes()).to_hex();
    match entry {
        Entry::Document => try_canonicalize_view(view, control)
            .map(|d| text(d.nquads()))
            .map_err(|e| format!("{e:?}")),
        Entry::CheckedDocument => try_canonicalize_checked_view(view, control)
            .map(|d| text(d.nquads()))
            .map_err(|e| format!("{e:?}")),
        Entry::Digest => try_canonical_digest_view(view, control)
            .map(hex)
            .map_err(|e| format!("{e:?}")),
        Entry::CheckedDigest => try_canonical_digest_checked_view(view, control)
            .map(hex)
            .map_err(|e| format!("{e:?}")),
        Entry::DocumentAndDigest => try_canonicalize_digest_view(view, control)
            .map(|(_, digest)| hex(digest))
            .map_err(|e| format!("{e:?}")),
        Entry::Graph => try_graph_digest_view(view, GRAPH, control)
            .map(hex)
            .map_err(|e| format!("{e:?}")),
    }
}

struct Measured {
    digest: String,
    total_polls: usize,
    first_output_poll: usize,
    scratch_max: u64,
    owned_max: u64,
}

fn measure(entry: Entry, dataset: &Arc<RdfDataset>) -> Measured {
    let view = Recording::new(dataset, u64::MAX, u64::MAX);
    let polls = Polls::counting();
    let mut control =
        CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
    let digest = run(entry, &view, &mut control).expect("an unconstrained run succeeds");
    let total_polls = polls.seen.load(Ordering::Relaxed);
    // The phase boundary: the smallest stop whose receipt says `Output`.
    let (mut low, mut high) = (1, total_polls);
    while low < high {
        let mid = low + (high - low) / 2;
        let polls = Polls::stopping_at(mid);
        let mut control =
            CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
        let probe = Recording::new(dataset, u64::MAX, u64::MAX);
        let stopped = run(entry, &probe, &mut control);
        assert!(
            stopped.is_err(),
            "a stop at poll {mid} of {total_polls} must refuse"
        );
        if control.receipts()[0].phase == CanonPhase::Output {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    Measured {
        digest,
        total_polls,
        first_output_poll: low,
        scratch_max: view.scratch.max(),
        owned_max: view.owned.max(),
    }
}

/// One entry over one fixture, as the labelling engine measured it.
struct Frozen {
    fixture: &'static str,
    entry: Entry,
    /// Every poll of the caller's stop signal, start to finish.
    polls: usize,
    /// The smallest stop that the run's receipt places in the output phase;
    /// the poll total for an entry that never reaches it.
    first_output: usize,
    /// The largest reservation the scratch account asked of its provider.
    scratch: u64,
    /// The largest reservation the owned-result account asked of its provider.
    owned: u64,
    /// SHA-256 of the canonical document (or the digest the entry returns).
    digest: &'static str,
}

const FROZEN: &[Frozen] = &[
    Frozen {
        fixture: "blank_free",
        entry: Entry::Document,
        polls: 183,
        first_output: 63,
        scratch: 67416,
        owned: 6044,
        digest: "ffa5774c571d3645ac144ea04f63f63c73b6f5121fc23e5e204f60d772834c25",
    },
    Frozen {
        fixture: "blank_free",
        entry: Entry::CheckedDocument,
        polls: 183,
        first_output: 63,
        scratch: 67416,
        owned: 6044,
        digest: "ffa5774c571d3645ac144ea04f63f63c73b6f5121fc23e5e204f60d772834c25",
    },
    Frozen {
        fixture: "blank_free",
        entry: Entry::Digest,
        polls: 62,
        first_output: 62,
        scratch: 67416,
        owned: 0,
        digest: "88a6fd566ab8882bc31c618498d1cd180ad8a813c4f4585ea5717ebd3cafed53",
    },
    Frozen {
        fixture: "blank_free",
        entry: Entry::CheckedDigest,
        polls: 62,
        first_output: 62,
        scratch: 67416,
        owned: 0,
        digest: "88a6fd566ab8882bc31c618498d1cd180ad8a813c4f4585ea5717ebd3cafed53",
    },
    Frozen {
        fixture: "blank_free",
        entry: Entry::DocumentAndDigest,
        polls: 183,
        first_output: 63,
        scratch: 67416,
        owned: 6044,
        digest: "88a6fd566ab8882bc31c618498d1cd180ad8a813c4f4585ea5717ebd3cafed53",
    },
    Frozen {
        fixture: "blank_free",
        entry: Entry::Graph,
        polls: 12,
        first_output: 12,
        scratch: 10396,
        owned: 0,
        digest: "763ec20a96475f19a075fcca8d06f0a0815a73d96ebd5513f1302028672928f1",
    },
    Frozen {
        fixture: "reifier",
        entry: Entry::Document,
        polls: 227,
        first_output: 115,
        scratch: 107_278,
        owned: 4948,
        digest: "cd4bdc4e32befd000e1bc050486e7d8779799483c6749635f91f5d7cb2dd6a26",
    },
    Frozen {
        fixture: "reifier",
        entry: Entry::CheckedDocument,
        polls: 227,
        first_output: 115,
        scratch: 107_278,
        owned: 4948,
        digest: "cd4bdc4e32befd000e1bc050486e7d8779799483c6749635f91f5d7cb2dd6a26",
    },
    Frozen {
        fixture: "reifier",
        entry: Entry::Digest,
        polls: 114,
        first_output: 114,
        scratch: 107_278,
        owned: 0,
        digest: "442726b364df93606a2ca4587dddb76bded5a657f76b40b3c0b7ed92f61cbeee",
    },
    Frozen {
        fixture: "reifier",
        entry: Entry::CheckedDigest,
        polls: 114,
        first_output: 114,
        scratch: 107_278,
        owned: 0,
        digest: "442726b364df93606a2ca4587dddb76bded5a657f76b40b3c0b7ed92f61cbeee",
    },
    Frozen {
        fixture: "reifier",
        entry: Entry::DocumentAndDigest,
        polls: 227,
        first_output: 115,
        scratch: 107_278,
        owned: 4948,
        digest: "442726b364df93606a2ca4587dddb76bded5a657f76b40b3c0b7ed92f61cbeee",
    },
    Frozen {
        fixture: "mixed",
        entry: Entry::Document,
        polls: 103,
        first_output: 53,
        scratch: 34503,
        owned: 1710,
        digest: "b0b05309017ce5de3b29e77be310a44553a503939720516c5444759223c26a7b",
    },
    Frozen {
        fixture: "mixed",
        entry: Entry::CheckedDocument,
        polls: 103,
        first_output: 53,
        scratch: 34503,
        owned: 1710,
        digest: "b0b05309017ce5de3b29e77be310a44553a503939720516c5444759223c26a7b",
    },
    Frozen {
        fixture: "mixed",
        entry: Entry::Digest,
        polls: 52,
        first_output: 52,
        scratch: 34503,
        owned: 0,
        digest: "e6eff0ca06b95ea978482c13fda1daff23c1ca0405d61fd14da5f23b7cad09b2",
    },
    Frozen {
        fixture: "mixed",
        entry: Entry::CheckedDigest,
        polls: 52,
        first_output: 52,
        scratch: 34503,
        owned: 0,
        digest: "e6eff0ca06b95ea978482c13fda1daff23c1ca0405d61fd14da5f23b7cad09b2",
    },
    Frozen {
        fixture: "mixed",
        entry: Entry::DocumentAndDigest,
        polls: 103,
        first_output: 53,
        scratch: 34503,
        owned: 1710,
        digest: "e6eff0ca06b95ea978482c13fda1daff23c1ca0405d61fd14da5f23b7cad09b2",
    },
];

fn dataset_of(fixture: &str) -> Arc<RdfDataset> {
    fixtures()
        .into_iter()
        .find_map(|(name, dataset)| (name == fixture).then_some(dataset))
        .expect("a frozen row names a fixture")
}

/// A caller meters canonicalization through its stop signal, so the number of
/// polls and where the output phase begins are part of what a run promises.
/// Digest entries build no document, so the output phase is their last poll;
/// document entries poll once per line of the document after it begins. The
/// digest is the stored content identity and must not move for any entry.
#[test]
fn stop_checkpoints_and_identity_match_the_frozen_construction() {
    for row in FROZEN {
        let measured = measure(row.entry, &dataset_of(row.fixture));
        let at = format!("{} {:?}", row.fixture, row.entry);
        assert_eq!(measured.total_polls, row.polls, "poll total of {at}");
        assert_eq!(
            measured.first_output_poll, row.first_output,
            "output boundary of {at}"
        );
        assert_eq!(measured.digest, row.digest, "identity of {at}");
    }
}

/// A bounded provider admits a run against a ceiling it chose from earlier
/// observations. Construction may ask for less than before, never more, so a run
/// whose ceiling is exactly the frozen maximum of each account still succeeds,
/// with the same identity, and no account ever asks above its frozen maximum.
#[test]
fn provider_reservations_never_exceed_the_frozen_maxima() {
    for row in FROZEN {
        let dataset = dataset_of(row.fixture);
        let at = format!("{} {:?}", row.fixture, row.entry);
        let measured = measure(row.entry, &dataset);
        assert!(
            measured.scratch_max <= row.scratch,
            "scratch maximum of {at}"
        );
        assert!(measured.owned_max <= row.owned, "owned maximum of {at}");
        let capped = Recording::new(&dataset, row.scratch, row.owned);
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        let digest = run(row.entry, &capped, &mut control)
            .unwrap_or_else(|error| panic!("{at} refused at the frozen ceiling: {error}"));
        assert_eq!(digest, row.digest, "identity of {at} at the ceiling");
    }
}

/// A single label must not add a storage header the former per-label table
/// did not need. Exercise both presentations of the private label storage.
#[test]
fn one_label_fits_the_previous_per_label_reservation() {
    let make = |with_blank| {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("https://example.org/p").unwrap();
        let object = builder.intern_iri("https://example.org/o").unwrap();
        let subject = if with_blank {
            builder.intern_blank("x", BlankScope::DEFAULT).unwrap()
        } else {
            builder.intern_iri("https://example.org/s").unwrap()
        };
        builder.push_quad(subject, predicate, object, None).unwrap();
        (builder.freeze().unwrap(), subject)
    };
    let (plain, _) = make(false);
    let (blank, id) = make(true);
    for (rdfc, expected) in [(false, "0"), (true, "c14n0")] {
        let document = |view: &Recording| {
            if rdfc {
                let mut control = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
                rdfc12::try_canonicalize_view(view, CanonHash::Sha256, &mut control)
            } else {
                let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
                try_canonicalize_view(view, &mut control)
            }
        };
        let plain_view = Recording::new(&plain, u64::MAX, u64::MAX);
        let plain_document = document(&plain_view).unwrap();
        let labelled = document(&Recording::new(&blank, u64::MAX, u64::MAX)).unwrap();
        let previous_limit = plain_view.owned.max() - plain_document.nquads().len() as u64
            + (labelled.nquads().len() + size_of::<(TermId, String)>() + expected.len()) as u64;
        let capped = Recording::new(&blank, u64::MAX, previous_limit);
        let canonical = document(&capped).unwrap();
        assert_eq!(canonical.label(&id), Some(expected));
        assert_eq!(canonical, labelled);
    }
}

/// Even when all first-degree hashes distinguish their blanks, their retained
/// storage is admitted during search. A provider may refuse it before the
/// engine issues any successful receipt or starts writing canonical output.
#[test]
fn first_degree_storage_is_admitted_before_canonical_output() {
    let mut builder = RdfDatasetBuilder::new();
    for index in 0..128 {
        let subject = builder
            .intern_blank(&format!("s{index}"), BlankScope::DEFAULT)
            .unwrap();
        let predicate = builder
            .intern_iri(&format!("https://example.org/p/{index}"))
            .unwrap();
        let object = builder
            .intern_blank(&format!("o{index}"), BlankScope::DEFAULT)
            .unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    let limit = 24 * 1024;
    let refused_view = Recording::new(&dataset, limit, u64::MAX);
    let mut control = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    assert!(matches!(
        rdfc12::try_canonicalize_view(&refused_view, CanonHash::Sha256, &mut control),
        Err(CanonError::Read(Refused(requested))) if requested > limit
    ));
    let [receipt] = control.receipts() else {
        panic!("source refusal must leave one receipt");
    };
    assert_eq!(receipt.phase, CanonPhase::Search);
    assert!(!receipt.completed);
    assert_eq!(receipt.work.total(), 0);
    assert_eq!(refused_view.owned.max(), 0);

    let mut control = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    let expected =
        rdfc12::try_canonicalize_view(dataset.as_ref(), CanonHash::Sha256, &mut control).unwrap();
    let admitted_view = Recording::new(&dataset, u64::MAX, u64::MAX);
    let mut control = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    let admitted =
        rdfc12::try_canonicalize_view(&admitted_view, CanonHash::Sha256, &mut control).unwrap();
    assert_eq!(admitted.nquads(), expected.nquads());
    assert_eq!(admitted.labels().count(), 256);
    assert!(control.receipts()[0].completed);
    assert_eq!(control.receipts()[0].work.total(), 0);
}

/// A workspace limit that covers the selected position-path growth exactly
/// admits the run. One byte less preserves the source's typed refusal, and
/// enables no new refusal for either pre-existing memory policy.
#[test]
fn rdfc_position_path_admission_preserves_the_source_refusal() {
    let mut builder = RdfDatasetBuilder::new();
    let s = builder.intern_iri("https://example.org/s").unwrap();
    let p = builder.intern_iri("https://example.org/p").unwrap();
    let a = builder.intern_blank("a", BlankScope::DEFAULT).unwrap();
    let b = builder.intern_blank("b", BlankScope::DEFAULT).unwrap();
    for (left, right) in [(a, b), (b, a)] {
        let mut term = builder.intern_triple(left, p, right).unwrap();
        // Keep only two symmetric blanks. The depth makes copying position
        // paths dominate the other scratch capacities on this fixture.
        for _ in 0..128 {
            term = builder.intern_triple(s, p, term).unwrap();
        }
        builder.push_quad(s, p, term, None).unwrap();
    }
    let data = builder.freeze().unwrap();
    let legacy = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    let positions = legacy.fork().with_rdfc_position_path_admission();
    let unbounded = Recording::new(&data, u64::MAX, u64::MAX);
    let expected =
        rdfc12::try_canonicalize_view(&unbounded, CanonHash::Sha256, &mut positions.fork())
            .unwrap();
    let limit = unbounded.scratch.max();
    let exact = Recording::new(&data, limit, u64::MAX);
    let mut admitted = positions.fork();
    let document = rdfc12::try_canonicalize_view(&exact, CanonHash::Sha256, &mut admitted).unwrap();
    assert_eq!(document, expected);
    let digest =
        rdfc12::try_flat_digest_view(&exact, CanonHash::Sha256, &mut positions.fork()).unwrap();
    assert_eq!(digest, ContentDigest::of(document.nquads().as_bytes()));

    let tight = Recording::new(&data, limit - 1, u64::MAX);
    let mut refused = positions.fork();
    let failure = rdfc12::try_canonicalize_view(&tight, CanonHash::Sha256, &mut refused);
    assert!(matches!(failure, Err(CanonError::Read(Refused(requested))) if requested == limit));
    let [receipt] = refused.receipts() else {
        panic!("the provider refusal must finalize one receipt");
    };
    assert_eq!(receipt.phase, CanonPhase::Search);
    assert!(!receipt.completed);
    assert!(receipt.work.total() > 0);
    assert_eq!(tight.scratch.live.load(Ordering::Relaxed), 0);
    assert_eq!(tight.owned.max(), 0);

    for mut unchanged in [legacy.fork(), legacy.fork().with_rdfc_issuer_admission()] {
        let view = Recording::new(&data, limit - 1, u64::MAX);
        let result = rdfc12::try_canonicalize_view(&view, CanonHash::Sha256, &mut unchanged)
            .expect("the earlier admission policies still accept the same ceiling");
        assert_eq!(result, document);
        assert_eq!(unchanged.receipts(), admitted.receipts());
    }
}

/// Issued labels must remain on the source account until the retained
/// output has a grant, and only the output's grant may outlive the call.
#[test]
fn rdfc_issuer_reservation_survives_the_owned_output_handoff() {
    let data = reifier();
    let legacy = Recording::with_shared_limit(&data, u64::MAX);
    let mut default = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    let expected = rdfc12::try_canonicalize_view(&legacy, CanonHash::Sha256, &mut default).unwrap();
    assert_eq!(legacy.scratch_at_owned_open.load(Ordering::Relaxed), 0);
    let old_bound = legacy.scratch.max();

    let mode =
        CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None).with_rdfc_issuer_admission();
    let mut view = Recording::new(&data, u64::MAX, u64::MAX);
    let trace = Arc::new(OwnedGrowth {
        scratch: Arc::clone(&view.scratch),
        changes: Mutex::new(Vec::new()),
    });
    view.owned_growth = Some(Arc::clone(&trace));
    let mut control = mode.fork();
    let labelled = rdfc12::try_canonicalize_view(&view, CanonHash::Sha256, &mut control).unwrap();
    assert_eq!(labelled.labels().len(), 14);
    assert_eq!(labelled.nquads(), expected.nquads());
    assert_eq!(control.receipts(), default.receipts());
    assert!(view.scratch_at_owned_open.load(Ordering::Relaxed) > 0);
    let label_bytes = labelled.labels().map(|(_, label)| label.len() as u64).sum();
    assert!(
        trace
            .changes
            .lock()
            .unwrap()
            .contains(&(label_bytes, label_bytes))
    );
    assert_eq!(view.scratch.live.load(Ordering::Relaxed), 0);
    assert!(view.owned.live.load(Ordering::Relaxed) > 0);
    drop(labelled);
    assert_eq!(view.owned.live.load(Ordering::Relaxed), 0);

    let bounded = Recording::with_shared_limit(&data, old_bound);
    let outcome = rdfc12::try_canonicalize_view(&bounded, CanonHash::Sha256, &mut mode.fork());
    assert!(matches!(
        outcome,
        Err(CanonError::Read(Refused(bytes)) | CanonError::OwnedAdmission(Refused(bytes)))
            if bytes > old_bound
    ));
    assert_eq!(bounded.scratch.live.load(Ordering::Relaxed), 0);

    let shared = Recording::with_shared_limit(&data, u64::MAX);
    let admitted =
        rdfc12::try_canonicalize_view(&shared, CanonHash::Sha256, &mut mode.fork()).unwrap();
    assert_eq!(admitted.nquads(), expected.nquads());
    assert!(shared.scratch.max() > old_bound);
    drop(admitted);
    assert_eq!(shared.scratch.live.load(Ordering::Relaxed), 0);
}

/// A stop that lands on any of the last polls of a run refuses with one
/// receipt that says the run did not complete. A run that builds the document
/// reports the output phase; a digest run ends inside the labelling, which
/// reports an earlier phase, and never the output.
#[test]
fn a_stop_on_the_last_polls_of_a_run_refuses_with_an_incomplete_receipt() {
    for (fixture, dataset) in fixtures() {
        for entry in ALL_ENTRIES
            .into_iter()
            // The graph entry names a graph only the first fixture holds.
            .filter(|e| !matches!(e, Entry::Graph) || fixture == "blank_free")
        {
            let counted = measure(entry, &dataset);
            for n in counted.total_polls - 2..=counted.total_polls {
                let polls = Polls::stopping_at(n);
                let mut control = CanonicalizationControl::new(
                    CANON_CORPUS_POLICY,
                    Some(&polls as &dyn StopSignal),
                );
                let view = Recording::new(&dataset, u64::MAX, u64::MAX);
                let at = format!(
                    "{fixture} {entry:?} stopped at {n} of {}",
                    counted.total_polls
                );
                assert!(run(entry, &view, &mut control).is_err(), "{at} refuses");
                let receipts = control.receipts();
                assert_eq!(receipts.len(), 1, "one receipt for {at}");
                assert_eq!(
                    receipts[0].phase == CanonPhase::Output,
                    !entry.digest_only(),
                    "phase of {at}"
                );
                assert!(!receipts[0].completed, "{at} did not complete");
            }
        }
    }
}

/// A digest-only run does not charge the provider for a document it does not
/// build. Measured against the document entry over the same fixture, neither
/// account asks for more, and a run still succeeds with both accounts capped
/// at the document run's maxima.
#[test]
fn a_digest_run_asks_its_provider_for_no_more_than_the_document_run() {
    for (fixture, dataset) in fixtures() {
        let document = measure(Entry::Document, &dataset);
        for entry in [Entry::Digest, Entry::CheckedDigest] {
            let at = format!("{fixture} {entry:?}");
            let measured = measure(entry, &dataset);
            assert!(
                measured.scratch_max <= document.scratch_max,
                "scratch of {at}"
            );
            assert!(measured.owned_max <= document.owned_max, "owned of {at}");
            let capped = Recording::new(&dataset, document.scratch_max, document.owned_max);
            let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
            let digest = run(entry, &capped, &mut control)
                .unwrap_or_else(|error| panic!("{at} refused at the document ceiling: {error}"));
            assert_eq!(digest, measured.digest, "identity of {at} at the ceiling");
        }
    }
}

/// A document run needs an owned workspace and is refused without one; a
/// digest run builds no document, asks for none and succeeds on the same view.
/// The neighbouring view that has an owned workspace succeeds for every entry.
#[test]
fn only_a_document_run_needs_an_owned_workspace() {
    let dataset = blank_free();
    for entry in ALL_ENTRIES {
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        let without = Recording::without_owned(&dataset);
        let outcome = run(entry, &without, &mut control);
        if entry.digest_only() {
            outcome.expect("a digest run needs no owned workspace");
        } else {
            let refused = outcome.expect_err("refused");
            assert!(
                refused.contains("OwnedWorkspaceUnavailable"),
                "{entry:?}: {refused}"
            );
        }
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        let with = Recording::new(&dataset, u64::MAX, u64::MAX);
        run(entry, &with, &mut control).expect("the neighbouring view succeeds");
    }
}

/// One line several blocks long: a stop raised on any poll of a digest run, the
/// polls between the blocks of that line included, refuses, and a stop after the
/// last poll does not. A digest is never returned from a run whose stop fired.
#[test]
fn a_stop_during_a_line_of_several_blocks_is_honoured_by_every_digest_entry() {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("https://example.org/s").unwrap();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let small = b.intern_iri("https://example.org/o").unwrap();
    let long = b
        .intern_literal(RdfLiteral::simple("x".repeat(5 * 64 * 1024 + 17)))
        .unwrap();
    b.push_quad(s, p, small, None).unwrap();
    b.push_quad(s, p, long, None).unwrap();
    let dataset = b.freeze().unwrap();
    for entry in ALL_ENTRIES
        .into_iter()
        .filter(|e| e.digest_only() || matches!(e, Entry::DocumentAndDigest))
        .filter(|e| !matches!(e, Entry::Graph))
    {
        let counted = measure(entry, &dataset);
        for n in 1..=counted.total_polls {
            let polls = Polls::stopping_at(n);
            let mut control =
                CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
            let view = Recording::new(&dataset, u64::MAX, u64::MAX);
            assert!(
                run(entry, &view, &mut control).is_err(),
                "{entry:?} stopped at poll {n} of {} returned a digest",
                counted.total_polls
            );
        }
        let polls = Polls::stopping_at(counted.total_polls + 1);
        let mut control =
            CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
        let view = Recording::new(&dataset, u64::MAX, u64::MAX);
        assert_eq!(run(entry, &view, &mut control).unwrap(), counted.digest);
    }
}

/// Many related hashes and very short RDF position paths isolate the search
/// inventory from the separate path admission option.
#[test]
fn rdfc_related_inventory_preserves_the_source_refusal() {
    let mut builder = RdfDatasetBuilder::new();
    let a = builder.intern_blank("a", BlankScope::DEFAULT).unwrap();
    let b = builder.intern_blank("b", BlankScope::DEFAULT).unwrap();
    for index in 0..64 {
        let p = builder
            .intern_iri(&format!("https://example.org/p/{index}"))
            .unwrap();
        builder.push_quad(a, p, b, None).unwrap();
        builder.push_quad(b, p, a, None).unwrap();
    }
    let data = builder.freeze().unwrap();
    let mut legacy = CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None);
    let inventory = legacy.fork().with_rdfc_related_inventory_admission();
    let measured = Recording::new(&data, u64::MAX, u64::MAX);
    let expected =
        rdfc12::try_canonicalize_view(&measured, CanonHash::Sha256, &mut legacy).unwrap();

    let bounded = Recording::new(&data, u64::MAX, u64::MAX);
    rdfc12::try_canonicalize_view(&bounded, CanonHash::Sha256, &mut inventory.fork()).unwrap();
    let limit = bounded.scratch.max();
    assert!(measured.scratch.max() < limit);
    let exact = Recording::new(&data, limit, u64::MAX);
    let mut admitted = inventory.fork();
    assert_eq!(
        rdfc12::try_canonicalize_view(&exact, CanonHash::Sha256, &mut admitted).unwrap(),
        expected
    );
    assert_eq!(admitted.receipts(), legacy.receipts());

    let tight = Recording::new(&data, limit - 1, u64::MAX);
    let mut refused = inventory.fork();
    assert!(matches!(
        rdfc12::try_canonicalize_view(&tight, CanonHash::Sha256, &mut refused),
        Err(CanonError::Read(Refused(requested))) if requested == limit
    ));
    let [receipt] = refused.receipts() else {
        panic!("the provider refusal must finalize one receipt");
    };
    assert_eq!(receipt.phase, CanonPhase::Search);
    assert!(!receipt.completed);
    assert!(receipt.work.total() > 0);
    assert_eq!(tight.scratch.live.load(Ordering::Relaxed), 0);
    assert_eq!(tight.owned.max(), 0);

    assert_eq!(
        rdfc12::try_canonicalize_view(&tight, CanonHash::Sha256, &mut legacy.fork()).unwrap(),
        expected
    );
}

// -----------------------------------------------------------------------------
// An RDFC-1.0 canonical state kept between calls over the same snapshot.
// -----------------------------------------------------------------------------

const FLAT_REQUEST: CanonRequest<'static> =
    CanonRequest::new(CanonHash::Sha256, CanonPresentation::FlatAssertion);
const OVERLAY_REQUEST: CanonRequest<'static> =
    CanonRequest::new(CanonHash::Sha256, CanonPresentation::Overlay);

type Prepared<T> = Result<T, PreparedCanonError<Refused, (), Refused>>;

/// A control under the RDFC corpus policy with no stop signal.
fn quiet() -> CanonicalizationControl<'static> {
    CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, None)
}

fn identified(dataset: &Arc<RdfDataset>) -> Recording {
    Recording::new(dataset, u64::MAX, u64::MAX).identified()
}

/// The key component a prepared call was refused for, if it was refused for one.
fn mismatch<T>(result: Prepared<T>) -> Option<PreparedRefusal> {
    result.err().and_then(|error| match error {
        PreparedCanonError::Mismatch(cause) => Some(cause),
        _ => None,
    })
}

/// Whether a prepared call was refused because the view presented other terms.
fn inconsistent<T>(result: Prepared<T>) -> bool {
    result.err().is_some_and(|error| {
        matches!(
            error,
            PreparedCanonError::View(ViewCanonError::Refused(CanonError::SourceInconsistent))
        )
    })
}

/// What a state serves for one request: the document and both digests.
type Served = (purrdf_core::Canonicalized, ContentDigest, [u8; 32]);

fn fresh_outputs(request: CanonRequest<'_>, view: &Recording) -> Served {
    let CanonFamily::Rdfc { hash, presentation } = request.family else {
        panic!("an RDFC request is expected");
    };
    match presentation {
        CanonPresentation::Overlay => (
            rdfc12::try_canonicalize_view(view, hash, &mut quiet()).unwrap(),
            rdfc12::try_canonical_sha256_view(view, hash, &mut quiet()).unwrap(),
            rdfc12::try_canonical_blake3_view(view, hash, &mut quiet()).unwrap(),
        ),
        CanonPresentation::FlatAssertion => (
            rdfc12::try_canonicalize_flat_view(view, hash, &mut quiet()).unwrap(),
            rdfc12::try_flat_digest_view(view, hash, &mut quiet()).unwrap(),
            rdfc12::try_flat_blake3_view(view, hash, &mut quiet()).unwrap(),
        ),
    }
}

fn reused_outputs(
    request: CanonRequest<'_>,
    view: &Recording,
    prepared: &PreparedCanon,
) -> Prepared<Served> {
    Ok((
        try_canonicalize_prepared_view(view, request, prepared, &mut quiet())?,
        try_digest_prepared_view(view, request, prepared, &mut quiet())?,
        try_blake3_prepared_view(view, request, prepared, &mut quiet())?,
    ))
}

/// Through a metered provider, on fixtures with graphs, nested triple terms,
/// composite literals that embed blank labels and every literal form, a prepared
/// state serves the document (bytes, labels and presentation) and both digests
/// of the entry that takes no state, in both presentations.
#[test]
fn a_prepared_state_serves_the_outputs_of_a_fresh_run_on_every_fixture() {
    for (name, dataset) in fixtures() {
        for request in [FLAT_REQUEST, OVERLAY_REQUEST] {
            let view = identified(&dataset);
            let prepared = prepare_canon_view(&view, request, &mut quiet()).unwrap();
            let reused = reused_outputs(request, &view, &prepared).unwrap();
            assert_eq!(
                reused,
                fresh_outputs(request, &view),
                "{name} {:?}",
                request.family
            );
        }
    }
}

/// A state is refused for a request or a view differing from its key in one
/// component, with that component as the cause, by every reusing entry. Each
/// refusal sits beside a neighbour that is served: the same request over the
/// same snapshot, and the same snapshot rebuilt as a separate dataset. A view
/// that cannot produce its identity is refused with its own identity error, at
/// reuse and at preparation, while the identified view is prepared and served.
#[test]
fn a_prepared_state_is_refused_for_the_key_component_that_differs_and_served_otherwise() {
    let dataset = reifier();
    let prepared = prepare_canon_view(&identified(&dataset), FLAT_REQUEST, &mut quiet()).unwrap();
    let rebuilt = reifier();
    let sha384 = CanonRequest::new(CanonHash::Sha384, CanonPresentation::FlatAssertion);
    let cases: [(&str, CanonRequest<'_>, Recording, Option<PreparedRefusal>); 6] = [
        ("same", FLAT_REQUEST, identified(&dataset), None),
        ("rebuilt", FLAT_REQUEST, identified(&rebuilt), None),
        (
            "hash",
            sha384,
            identified(&dataset),
            Some(PreparedRefusal::Hash),
        ),
        (
            "presentation",
            OVERLAY_REQUEST,
            identified(&dataset),
            Some(PreparedRefusal::Presentation),
        ),
        (
            "scope",
            FLAT_REQUEST.in_graph(GRAPH),
            identified(&dataset),
            Some(PreparedRefusal::Selection),
        ),
        (
            "snapshot",
            FLAT_REQUEST,
            identified(&mixed()),
            Some(PreparedRefusal::Snapshot),
        ),
    ];
    for (what, request, view, expected) in cases {
        let document = try_canonicalize_prepared_view(&view, request, &prepared, &mut quiet());
        let digest = try_digest_prepared_view(&view, request, &prepared, &mut quiet());
        let blake3 = try_blake3_prepared_view(&view, request, &prepared, &mut quiet());
        if expected.is_none() {
            assert!(
                document.is_ok() && digest.is_ok() && blake3.is_ok(),
                "{what}"
            );
        }
        assert_eq!(expected, mismatch(document), "document: {what}");
        assert_eq!(expected, mismatch(digest), "digest: {what}");
        assert_eq!(expected, mismatch(blake3), "blake3: {what}");
    }
    let unidentified = Recording::new(&dataset, u64::MAX, u64::MAX);
    assert!(matches!(
        try_digest_prepared_view(&unidentified, FLAT_REQUEST, &prepared, &mut quiet()),
        Err(PreparedCanonError::Identity(Refused(0)))
    ));
    assert!(matches!(
        prepare_canon_view(&unidentified, FLAT_REQUEST, &mut quiet()),
        Err(PreparedCanonError::Identity(Refused(0)))
    ));
}

/// A state prepared for one named graph serves that graph's document and is
/// refused for the whole dataset and for another graph; a graph the view does
/// not hold is prepared and served as the empty document, as the graph entry
/// returns it.
#[test]
fn a_graph_scoped_state_is_refused_for_another_scope_and_matches_the_graph_entry() {
    let dataset = blank_free();
    let view = identified(&dataset);
    let request = FLAT_REQUEST.in_graph(GRAPH);
    let prepared = prepare_canon_view(&view, request, &mut quiet()).unwrap();
    let fresh =
        rdfc12::try_canonicalize_flat_graph_view(&view, GRAPH, CanonHash::Sha256, &mut quiet())
            .unwrap();
    assert!(!fresh.nquads().is_empty(), "the graph holds rows");
    assert_eq!(
        try_canonicalize_prepared_view(&view, request, &prepared, &mut quiet()).unwrap(),
        fresh
    );
    for other in [
        FLAT_REQUEST,
        FLAT_REQUEST.in_graph("https://example.org/g/2"),
    ] {
        let refused = try_canonicalize_prepared_view(&view, other, &prepared, &mut quiet());
        assert_eq!(Some(PreparedRefusal::Selection), mismatch(refused));
    }
    let absent_graph = "https://example.org/g/absent";
    let absent = FLAT_REQUEST.in_graph(absent_graph);
    let empty = prepare_canon_view(&view, absent, &mut quiet()).unwrap();
    assert_eq!(empty.line_count(), 0);
    assert_eq!(
        try_canonicalize_prepared_view(&view, absent, &empty, &mut quiet()).unwrap(),
        rdfc12::try_canonicalize_flat_graph_view(
            &view,
            absent_graph,
            CanonHash::Sha256,
            &mut quiet()
        )
        .unwrap()
    );
    assert_eq!(
        try_digest_prepared_view(&view, absent, &empty, &mut quiet()).unwrap(),
        ContentDigest::of(b"")
    );
}

/// A refused reuse is neither a rebuild nor a reuse: its receipt shows one
/// poll, a run that never left preparation, no charged search work and no
/// completion; the neighbouring request that is served completes in the output
/// phase.
#[test]
fn a_refused_reuse_does_no_canonical_work() {
    let dataset = reifier();
    let view = identified(&dataset);
    let prepared = prepare_canon_view(&view, FLAT_REQUEST, &mut quiet()).unwrap();
    let polls = Polls::counting();
    let mut control =
        CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
    let refused = try_digest_prepared_view(&view, OVERLAY_REQUEST, &prepared, &mut control);
    assert_eq!(mismatch(refused), Some(PreparedRefusal::Presentation));
    let receipt = &control.receipts()[0];
    assert_eq!(receipt.phase, CanonPhase::Preparation);
    assert_eq!(receipt.work.total(), 0);
    assert!(!receipt.completed);
    assert_eq!(
        polls.seen.load(Ordering::Relaxed),
        1,
        "one poll, then refusal"
    );
    let served = try_digest_prepared_view(&view, FLAT_REQUEST, &prepared, &mut control).unwrap();
    assert_eq!(
        served,
        rdfc12::try_flat_digest_view(&view, CanonHash::Sha256, &mut quiet()).unwrap()
    );
    let receipt = &control.receipts()[1];
    assert_eq!(receipt.phase, CanonPhase::Output);
    assert!(receipt.completed);
}

/// Rings of identical blank nodes collide at first degree, so a fresh run searches.
fn symmetric() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    for ring in 0..6 {
        let nodes: Vec<_> = (0..4)
            .map(|i| {
                b.intern_blank(&format!("r{ring}_{i}"), BlankScope::DEFAULT)
                    .unwrap()
            })
            .collect();
        for i in 0..4 {
            b.push_quad(nodes[i], p, nodes[(i + 1) % 4], None).unwrap();
        }
    }
    b.freeze().unwrap()
}

/// The label search is paid once, by the call that prepares: over a symmetric
/// dataset the preparing call charges the search work of a fresh run, and each
/// reusing call charges none, states the configuration of the matching entry
/// and completes in the output phase.
#[test]
fn a_reusing_run_charges_no_search_work_and_states_its_configuration() {
    let dataset = symmetric();
    let view = identified(&dataset);
    let mut fresh = quiet();
    let expected = rdfc12::try_flat_digest_view(&view, CanonHash::Sha256, &mut fresh).unwrap();
    assert!(fresh.receipts()[0].work.total() > 0, "the fixture searches");
    let mut preparing = quiet();
    let prepared = prepare_canon_view(&view, FLAT_REQUEST, &mut preparing).unwrap();
    assert_eq!(preparing.receipts()[0].work, fresh.receipts()[0].work);
    let mut reusing = quiet();
    let digest = try_digest_prepared_view(&view, FLAT_REQUEST, &prepared, &mut reusing).unwrap();
    try_canonicalize_prepared_view(&view, FLAT_REQUEST, &prepared, &mut reusing).unwrap();
    try_blake3_prepared_view(&view, FLAT_REQUEST, &prepared, &mut reusing).unwrap();
    assert_eq!(digest, expected);
    for (receipt, output) in reusing.receipts().iter().zip([
        CanonOutput::Sha256Digest,
        CanonOutput::Document,
        CanonOutput::Blake3Digest,
    ]) {
        assert_eq!(receipt.work.total(), 0, "{output:?} repeated no search");
        assert_eq!(receipt.phase, CanonPhase::Output);
        assert!(receipt.completed);
        assert_eq!(
            receipt.configuration,
            SearchConfiguration::Rdfc {
                profile_version: rdfc12::CANON_PROFILE_VERSION,
                hash: CanonHash::Sha256,
                presentation: CanonPresentation::FlatAssertion,
                selection: CanonSelection::Dataset,
                output,
            }
        );
    }
}

/// The caller's stop is honoured at every poll of a reusing run, which then
/// returns no result and a receipt that says it did not complete; a stop after
/// the last poll leaves the run complete.
#[test]
fn a_stop_on_any_poll_of_a_reusing_run_refuses_and_one_after_the_last_does_not() {
    type Run = fn(&Recording, &PreparedCanon, &mut CanonicalizationControl<'_>) -> bool;
    let dataset = reifier();
    let view = identified(&dataset);
    let prepared = prepare_canon_view(&view, FLAT_REQUEST, &mut quiet()).unwrap();
    let entries: [(&str, Run); 3] = [
        ("document", |v, p, c| {
            try_canonicalize_prepared_view(v, FLAT_REQUEST, p, c).is_ok()
        }),
        ("sha256", |v, p, c| {
            try_digest_prepared_view(v, FLAT_REQUEST, p, c).is_ok()
        }),
        ("blake3", |v, p, c| {
            try_blake3_prepared_view(v, FLAT_REQUEST, p, c).is_ok()
        }),
    ];
    for (name, entry) in entries {
        let counting = Polls::counting();
        let mut control =
            CanonicalizationControl::new(RDFC_V2_CORPUS_POLICY, Some(&counting as &dyn StopSignal));
        assert!(entry(&view, &prepared, &mut control), "{name} completes");
        let total = counting.seen.load(Ordering::Relaxed);
        for n in 1..=total + 1 {
            let polls = Polls::stopping_at(n);
            let mut control = CanonicalizationControl::new(
                RDFC_V2_CORPUS_POLICY,
                Some(&polls as &dyn StopSignal),
            );
            let completed = entry(&view, &prepared, &mut control);
            assert_eq!(
                completed,
                n > total,
                "{name} stopped at poll {n} of {total}"
            );
            assert_eq!(control.receipts()[0].completed, completed, "{name} at {n}");
        }
    }
}

/// A prepared state is charged to the source's owned account when built and no
/// scratch outlives the call; the charge stays while any clone lives and is
/// released with the last. An owned account of exactly the state's size admits
/// it, one byte less refuses it with the provider's own refusal, and a source
/// without an owned account cannot prepare.
#[test]
fn the_prepared_state_is_charged_to_the_owned_account_and_released_with_it() {
    let dataset = reifier();
    let view = identified(&dataset);
    let prepared = prepare_canon_view(&view, FLAT_REQUEST, &mut quiet()).unwrap();
    let held = prepared.retained_bytes() as u64;
    assert!(held > 0);
    assert_eq!(view.owned.live(), held, "the account holds the state");
    assert_eq!(view.scratch.live(), 0, "no scratch outlives the call");
    let clone = prepared.clone();
    drop(prepared);
    assert_eq!(view.owned.live(), held, "a clone keeps the charge");
    drop(clone);
    assert_eq!(view.owned.live(), 0, "the last clone releases it");

    let exact = Recording::new(&dataset, u64::MAX, held).identified();
    prepare_canon_view(&exact, FLAT_REQUEST, &mut quiet()).expect("the exact size is admitted");
    let below = Recording::new(&dataset, u64::MAX, held - 1).identified();
    let refused = prepare_canon_view(&below, FLAT_REQUEST, &mut quiet());
    assert!(
        matches!(
            refused,
            Err(PreparedCanonError::View(ViewCanonError::Refused(
                CanonError::OwnedAdmission(Refused(_))
            )))
        ),
        "{refused:?}"
    );
    let without = Recording::without_owned(&dataset).identified();
    let unavailable = prepare_canon_view(&without, FLAT_REQUEST, &mut quiet());
    assert!(
        matches!(
            unavailable,
            Err(PreparedCanonError::View(ViewCanonError::Refused(
                CanonError::OwnedWorkspaceUnavailable
            )))
        ),
        "{unavailable:?}"
    );
}

/// Quad data with `lines` rows and `blanks` blank nodes, each blank told apart
/// by its own literal; no graphs and no triple terms. The first `lists` of those
/// literals are composite and name their blank node, so the canonical form
/// rewrites them.
fn quads_with_blanks(lines: usize, blanks: usize, lists: usize) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let q = b.intern_iri("https://example.org/q").unwrap();
    for i in 0..blanks {
        let node = b
            .intern_blank(&format!("n{i}"), BlankScope::DEFAULT)
            .unwrap();
        let tag = if i < lists {
            RdfLiteral::typed(format!("[_:n{i}, {i}]"), LIST)
        } else {
            RdfLiteral::simple(format!("tag-{i}"))
        };
        let tag = b.intern_literal(tag).unwrap();
        b.push_quad(node, q, tag, None).unwrap();
    }
    for i in blanks..lines {
        let s = b
            .intern_iri(&format!("https://example.org/s/{i:06}"))
            .unwrap();
        let o = b
            .intern_literal(RdfLiteral::simple(format!("value {}", i % 97)))
            .unwrap();
        b.push_quad(s, p, o, None).unwrap();
    }
    b.freeze().unwrap()
}

/// The space-separated tokens of one canonical line, a literal with its quotes,
/// datatype and tag as one.
fn tokens(row: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = row;
    while !rest.is_empty() {
        let quoted = rest
            .strip_prefix('"')
            .map_or(0, |inner| inner.find('"').unwrap() + 2);
        let end = rest[quoted..]
            .find(' ')
            .map_or(rest.len(), |at| quoted + at);
        found.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    found
}

/// Holds one prepared state to the bound [`PreparedCanon`] states, with `I` the
/// size of the view's term identifier: at most
/// `4W + (I + 8)S + 16R + (I + 8)B + T + N` plus a fixed header for `W` rank
/// words, `S` symbols (the distinct leaves and the six fixed tokens), `R`
/// rewritten literals, `B` blank nodes, `T` bytes of label and rewritten literal
/// text and `N` bytes of the graph IRI; and, for this quad data, at most
/// `(20 + 4(I + 8))L + 6(I + 8)` for `L` lines plus the same blank-node,
/// rewritten-literal and graph terms. A state for a graph the view does not hold
/// has no lines and no blank nodes, and keeps only the header and the IRI.
fn assert_within_the_stated_bound<D>(view: &D, lines: usize, blanks: usize, lists: usize)
where
    D: FallibleDatasetView + ContentIdentified,
    D::Error: fmt::Debug,
    D::Evidence: fmt::Debug,
    D::IdentityError: fmt::Debug,
{
    const HEADER: usize = 1024;
    const FIXED: usize = 6;
    let id = size_of::<D::Id>();
    let prepared = prepare_canon_view(view, FLAT_REQUEST, &mut quiet()).unwrap();
    let document =
        try_canonicalize_prepared_view(view, FLAT_REQUEST, &prepared, &mut quiet()).unwrap();
    let rows: Vec<&str> = document.nquads().lines().collect();
    assert_eq!(rows.len(), lines);
    assert_eq!(prepared.line_count(), lines);
    assert_eq!(prepared.blank_count(), blanks);
    // Words: one per token, the `.` terminator included. Leaves: the distinct
    // tokens other than the terminator.
    let mut words = 0usize;
    let mut leaves = std::collections::BTreeSet::new();
    for row in &rows {
        for token in tokens(row) {
            words += 1;
            if token != "." {
                leaves.insert(token);
            }
        }
    }
    let rewritten: Vec<&str> = leaves
        .iter()
        .copied()
        .filter(|token| token.ends_with(&format!("^^<{LIST}>")))
        .collect();
    assert_eq!(rewritten.len(), lists, "every composite literal is found");
    let text: usize = document
        .labels()
        .map(|(_, label)| label.len())
        .chain(rewritten.iter().map(|token| token.len()))
        .sum();
    let per_blank = 16 * rewritten.len() + (id + 8) * blanks + text + HEADER;
    let stated = 4 * words + (id + 8) * (leaves.len() + FIXED) + per_blank;
    let per_line = (20 + 4 * (id + 8)) * lines + FIXED * (id + 8) + per_blank;
    let held = prepared.retained_bytes();
    let case = format!("{lines} lines, {blanks} blanks, {lists} lists, {id}-byte id");
    assert!(held <= stated, "{case}: {held} > {stated}");
    assert!(held <= per_line, "{case}: {held} > {per_line}");

    let long_graph = format!("https://example.org/g/{}", "x".repeat(4000));
    let absent =
        prepare_canon_view(view, FLAT_REQUEST.in_graph(&long_graph), &mut quiet()).unwrap();
    assert_eq!(absent.line_count(), 0, "{case}: the graph is absent");
    assert!(
        absent.retained_bytes() >= long_graph.len(),
        "{case}: the graph IRI is charged"
    );
    assert!(
        absent.retained_bytes() <= long_graph.len() + HEADER,
        "{case}: a graph-scoped state is held to the header and the IRI: {} > {}",
        absent.retained_bytes(),
        long_graph.len() + HEADER
    );
    assert_default_within_the_stated_bound(view, blanks, &long_graph);
}

/// Holds one default-family state to its bound `D + B * size_of::<(Id,
/// Range<usize>)>() + T + N` plus a fixed header, for `D` document bytes, `B`
/// blank nodes, `T` bytes of label text and `N` bytes of graph IRI: whole-dataset,
/// and for a graph the view does not hold, where only the header and the IRI
/// remain.
fn assert_default_within_the_stated_bound<D>(view: &D, blanks: usize, long_graph: &str)
where
    D: FallibleDatasetView + ContentIdentified,
    D::Error: fmt::Debug,
    D::Evidence: fmt::Debug,
    D::IdentityError: fmt::Debug,
{
    const HEADER: usize = 1024;
    let entry = size_of::<(D::Id, std::ops::Range<usize>)>();
    let request = CanonRequest::labelling();
    let prepared = prepare_canon_view(view, request, &mut lines_control!()).unwrap();
    let document =
        try_canonicalize_prepared_view(view, request, &prepared, &mut lines_control!()).unwrap();
    assert_eq!(prepared.blank_count(), blanks);
    assert_eq!(prepared.document_len(), document.nquads().len());
    let text: usize = document.labels().map(|(_, label)| label.len()).sum();
    let stated = document.nquads().len() + entry * blanks + text + HEADER;
    assert!(
        prepared.retained_bytes() <= stated,
        "default family, {blanks} blanks: {} > {stated}",
        prepared.retained_bytes()
    );
    let absent =
        prepare_canon_view(view, request.in_graph(long_graph), &mut lines_control!()).unwrap();
    assert_eq!(absent.line_count(), 0);
    assert!(absent.retained_bytes() >= long_graph.len());
    assert!(absent.retained_bytes() <= long_graph.len() + HEADER);
}

/// The retained bytes of a prepared state stay within the bound its
/// documentation states in lines, blank nodes, rewritten literals and the width
/// of the view's term identifier: over a resident dataset (a four-byte
/// identifier) and over a delta view of the same data (an eight-byte one), with
/// and without composite literals the canonical form rewrites.
#[test]
fn the_prepared_state_stays_within_its_stated_bound_in_lines_and_blank_nodes() {
    assert_eq!(size_of::<TermId>(), 4);
    assert_eq!(size_of::<purrdf_core::DeltaViewId>(), 8);
    for (lines, blanks, lists) in [
        (200, 0, 0),
        (200, 40, 0),
        (2000, 300, 0),
        (2000, 1, 1),
        (2000, 300, 120),
    ] {
        let dataset = quads_with_blanks(lines, blanks, lists);
        assert_within_the_stated_bound(&identified(&dataset), lines, blanks, lists);
        let delta = purrdf_core::MutableDataset::new(Arc::clone(&dataset))
            .snapshot_view()
            .unwrap();
        assert_within_the_stated_bound(&delta, lines, blanks, lists);
    }
}

/// One blank node, one quad about it, and one more quad whose subject is an IRI
/// or, with `second_blank`, a second blank node interned in the IRI's place.
fn one_subject_swapped(second_blank: bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let subject = if second_blank {
        b.intern_blank("x", BlankScope::DEFAULT).unwrap()
    } else {
        b.intern_iri("https://example.org/s").unwrap()
    };
    let value = b.intern_literal(RdfLiteral::simple("v")).unwrap();
    let node = b.intern_blank("b0", BlankScope::DEFAULT).unwrap();
    b.push_quad(subject, p, value, None).unwrap();
    b.push_quad(node, p, value, None).unwrap();
    b.freeze().unwrap()
}

/// A view that reports the identity a state was built from while presenting
/// other terms is refused as inconsistent by every reusing entry, and does not
/// panic or return output: where it presents a blank node in place of a recorded
/// IRI, and where it presents an IRI in place of a recorded blank node. The view
/// that holds the snapshot is served.
#[test]
fn a_view_presenting_other_terms_under_the_state_identity_is_refused() {
    for (prepared_with_blank, presented_with_blank) in [(false, true), (true, false)] {
        let prepared_from = one_subject_swapped(prepared_with_blank);
        let honest = identified(&prepared_from);
        let prepared = prepare_canon_view(&honest, FLAT_REQUEST, &mut quiet()).unwrap();
        reused_outputs(FLAT_REQUEST, &honest, &prepared).expect("the bound snapshot is served");
        let lying = Recording::new(
            &one_subject_swapped(presented_with_blank),
            u64::MAX,
            u64::MAX,
        )
        .claiming(&prepared_from);
        let case = format!("prepared with blank: {prepared_with_blank}");
        assert!(
            inconsistent(try_canonicalize_prepared_view(
                &lying,
                FLAT_REQUEST,
                &prepared,
                &mut quiet()
            )),
            "{case}"
        );
        assert!(
            inconsistent(try_digest_prepared_view(
                &lying,
                FLAT_REQUEST,
                &prepared,
                &mut quiet()
            )),
            "{case}"
        );
        assert!(
            inconsistent(try_blake3_prepared_view(
                &lying,
                FLAT_REQUEST,
                &prepared,
                &mut quiet()
            )),
            "{case}"
        );
    }
}

// -----------------------------------------------------------------------------
// The default family: a canonical state of the nested-refinement labelling.
// -----------------------------------------------------------------------------

fn blake3_of(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = purrdf_hash::blake3::Hasher::new();
    hasher.update(bytes);
    *hasher.finalize().as_bytes()
}

/// What a default-family state serves: the document, the digest of its line
/// sequence, and SHA-256 and BLAKE3 over the document.
type ServedLines = (
    purrdf_core::Canonicalized,
    Digest32,
    ContentDigest,
    [u8; 32],
);

fn fresh_lines(graph: Option<&str>, view: &Recording) -> ServedLines {
    let (document, digest) = match graph {
        None => (
            try_canonicalize_view(view, &mut lines_control!()).unwrap(),
            try_canonical_digest_view(view, &mut lines_control!()).unwrap(),
        ),
        Some(graph) => (
            purrdf_core::try_canonicalize_graph_view(view, graph, &mut lines_control!()).unwrap(),
            try_graph_digest_view(view, graph, &mut lines_control!()).unwrap(),
        ),
    };
    let bytes = document.nquads().as_bytes();
    let (sha, blake) = (ContentDigest::of(bytes), blake3_of(bytes));
    (document, digest, sha, blake)
}

fn reused_lines(
    request: CanonRequest<'_>,
    view: &Recording,
    prepared: &PreparedCanon,
) -> Prepared<ServedLines> {
    Ok((
        try_canonicalize_prepared_view(view, request, prepared, &mut lines_control!())?,
        try_lines_digest_prepared_view(view, request, prepared, &mut lines_control!())?,
        try_digest_prepared_view(view, request, prepared, &mut lines_control!())?,
        try_blake3_prepared_view(view, request, prepared, &mut lines_control!())?,
    ))
}

/// On every fixture, whole and per graph, a default-family state serves the
/// document (bytes, labels and presentation), the digest of the line sequence
/// and the hashes of the document of the entries that take no state, and serves
/// them again on a second use.
#[test]
fn a_prepared_default_state_serves_the_outputs_of_a_fresh_run_on_every_fixture() {
    for (name, dataset) in fixtures() {
        for graph in [None, Some(GRAPH), Some("https://example.org/g/absent")] {
            let view = identified(&dataset);
            let request = graph.map_or(CanonRequest::labelling(), |g| {
                CanonRequest::labelling().in_graph(g)
            });
            let prepared = prepare_canon_view(&view, request, &mut lines_control!()).unwrap();
            let fresh = fresh_lines(graph, &view);
            assert_eq!(prepared.line_count(), fresh.0.nquads().lines().count());
            assert_eq!(prepared.blank_count(), fresh.0.label_count());
            assert_eq!(prepared.document_len(), fresh.0.nquads().len());
            for use_number in 0..2 {
                let reused = reused_lines(request, &view, &prepared).unwrap();
                assert_eq!(reused, fresh, "{name} {graph:?} use {use_number}");
            }
        }
    }
}

/// A default-family state is refused for the key component that differs, by
/// every reusing entry, beside neighbours that are served: the same request over
/// the same snapshot and over a rebuilt equal dataset. An RDFC-1.0 request is
/// refused for a default-family state, a default-family request for an RDFC-1.0
/// state, and the digest of a line sequence for any RDFC-1.0 request.
#[test]
fn a_prepared_default_state_is_refused_for_the_key_component_that_differs() {
    let dataset = reifier();
    let prepared = prepare_canon_view(
        &identified(&dataset),
        CanonRequest::labelling(),
        &mut lines_control!(),
    )
    .unwrap();
    let rdfc = prepare_canon_view(&identified(&dataset), FLAT_REQUEST, &mut quiet()).unwrap();
    let rebuilt = reifier();
    let cases: [(&str, CanonRequest<'_>, Recording, Option<PreparedRefusal>); 5] = [
        (
            "same",
            CanonRequest::labelling(),
            identified(&dataset),
            None,
        ),
        (
            "rebuilt",
            CanonRequest::labelling(),
            identified(&rebuilt),
            None,
        ),
        (
            "family",
            FLAT_REQUEST,
            identified(&dataset),
            Some(PreparedRefusal::Family),
        ),
        (
            "scope",
            CanonRequest::labelling().in_graph(GRAPH),
            identified(&dataset),
            Some(PreparedRefusal::Selection),
        ),
        (
            "snapshot",
            CanonRequest::labelling(),
            identified(&mixed()),
            Some(PreparedRefusal::Snapshot),
        ),
    ];
    for (what, request, view, expected) in cases {
        let results = [
            mismatch(
                try_canonicalize_prepared_view(&view, request, &prepared, &mut quiet()).map(drop),
            ),
            mismatch(try_digest_prepared_view(&view, request, &prepared, &mut quiet()).map(drop)),
            mismatch(try_blake3_prepared_view(&view, request, &prepared, &mut quiet()).map(drop)),
            mismatch(
                try_lines_digest_prepared_view(&view, request, &prepared, &mut quiet()).map(drop),
            ),
        ];
        assert_eq!([expected; 4], results, "{what}");
        if expected.is_none() {
            reused_lines(request, &view, &prepared).unwrap_or_else(|_| panic!("{what} is served"));
        }
    }
    // The state of the other family is refused for a default-family request, and
    // the RDFC-1.0 state keeps being served for its own request.
    let view = identified(&dataset);
    for refused in [
        mismatch(
            try_canonicalize_prepared_view(&view, CanonRequest::labelling(), &rdfc, &mut quiet())
                .map(drop),
        ),
        mismatch(
            try_lines_digest_prepared_view(&view, FLAT_REQUEST, &rdfc, &mut quiet()).map(drop),
        ),
    ] {
        assert_eq!(refused, Some(PreparedRefusal::Family));
    }
    reused_outputs(FLAT_REQUEST, &view, &rdfc).expect("the RDFC-1.0 state is served");
    let unidentified = Recording::new(&dataset, u64::MAX, u64::MAX);
    assert!(matches!(
        prepare_canon_view(
            &unidentified,
            CanonRequest::labelling(),
            &mut lines_control!()
        ),
        Err(PreparedCanonError::Identity(Refused(0)))
    ));
}

/// The label search is paid once, by the call that prepares: the preparing call
/// charges the labelling work of a fresh run, and each reusing call charges none,
/// states the configuration of the matching entry and completes in the output
/// phase.
#[test]
fn a_reusing_default_run_charges_no_search_work_and_states_its_configuration() {
    let dataset = symmetric();
    let view = identified(&dataset);
    let mut fresh = lines_control!();
    let expected = try_canonical_digest_view(&view, &mut fresh).unwrap();
    assert!(fresh.receipts()[0].work.total() > 0, "the fixture searches");
    let mut preparing = lines_control!();
    let request = CanonRequest::labelling();
    let prepared = prepare_canon_view(&view, request, &mut preparing).unwrap();
    assert_eq!(preparing.receipts()[0].work, fresh.receipts()[0].work);
    let mut reusing = lines_control!();
    let digest = try_lines_digest_prepared_view(&view, request, &prepared, &mut reusing).unwrap();
    try_canonicalize_prepared_view(&view, request, &prepared, &mut reusing).unwrap();
    try_digest_prepared_view(&view, request, &prepared, &mut reusing).unwrap();
    try_blake3_prepared_view(&view, request, &prepared, &mut reusing).unwrap();
    assert_eq!(digest, expected);
    for (receipt, output) in reusing.receipts().iter().zip([
        CanonOutput::LinesDigest,
        CanonOutput::Document,
        CanonOutput::Sha256Digest,
        CanonOutput::Blake3Digest,
    ]) {
        assert_eq!(receipt.work.total(), 0, "{output:?} repeated no search");
        assert_eq!(receipt.phase, CanonPhase::Output);
        assert!(receipt.completed);
        assert_eq!(
            receipt.configuration,
            SearchConfiguration::Labelling {
                version: purrdf_core::CANON_LABELLING_VERSION,
                selection: CanonSelection::Dataset,
                output,
            }
        );
    }
}

/// The caller's stop is honoured at every poll of a default-family reusing run,
/// which then returns no result and a receipt that says it did not complete; a
/// stop after the last poll leaves the run complete. A reusing call does not
/// apply a search policy that would refuse the search.
#[test]
fn a_stop_on_any_poll_of_a_default_reusing_run_refuses_and_one_after_the_last_does_not() {
    type Run = fn(&Recording, &PreparedCanon, &mut CanonicalizationControl<'_>) -> bool;
    let dataset = reifier();
    let view = identified(&dataset);
    let request = CanonRequest::labelling();
    let prepared = prepare_canon_view(&view, request, &mut lines_control!()).unwrap();
    let entries: [(&str, Run); 4] = [
        ("document", |v, p, c| {
            try_canonicalize_prepared_view(v, CanonRequest::labelling(), p, c).is_ok()
        }),
        ("lines digest", |v, p, c| {
            try_lines_digest_prepared_view(v, CanonRequest::labelling(), p, c).is_ok()
        }),
        ("sha256", |v, p, c| {
            try_digest_prepared_view(v, CanonRequest::labelling(), p, c).is_ok()
        }),
        ("blake3", |v, p, c| {
            try_blake3_prepared_view(v, CanonRequest::labelling(), p, c).is_ok()
        }),
    ];
    for (name, entry) in entries {
        let counting = Polls::counting();
        let mut control =
            CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&counting as &dyn StopSignal));
        assert!(entry(&view, &prepared, &mut control), "{name} completes");
        let total = counting.seen.load(Ordering::Relaxed);
        assert!(total >= 2, "{name} polls at the start and before it ends");
        for n in 1..=total + 1 {
            let polls = Polls::stopping_at(n);
            let mut control =
                CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&polls as &dyn StopSignal));
            let completed = entry(&view, &prepared, &mut control);
            assert_eq!(
                completed,
                n > total,
                "{name} stopped at poll {n} of {total}"
            );
            assert_eq!(control.receipts()[0].completed, completed, "{name} at {n}");
        }
    }
    // The search policy governs the call that prepares, not the calls that reuse.
    let searching = identified(&symmetric());
    let prepared = prepare_canon_view(&searching, FLAT_REQUEST, &mut quiet()).unwrap();
    let mut refusing = CanonicalizationControl::new(purrdf_core::SearchPolicy::Finite(0), None);
    assert!(
        prepare_canon_view(&searching, FLAT_REQUEST, &mut refusing).is_err(),
        "a policy that refuses the search refuses the call that prepares"
    );
    assert!(
        try_canonicalize_prepared_view(&searching, FLAT_REQUEST, &prepared, &mut refusing).is_ok(),
        "the search policy governed the call that prepared the state"
    );
    let lines = prepare_canon_view(&searching, request, &mut lines_control!()).unwrap();
    assert!(
        try_canonicalize_prepared_view(&searching, request, &lines, &mut refusing).is_ok(),
        "the default family does not apply it either"
    );
}

/// A default-family state is charged to the source's owned account, document
/// included, and released with its last clone; an account of exactly its size
/// admits it and one byte less refuses it with the provider's own refusal.
#[test]
fn the_prepared_default_state_is_charged_to_the_owned_account_and_released_with_it() {
    let dataset = reifier();
    let view = identified(&dataset);
    let request = CanonRequest::labelling();
    let prepared = prepare_canon_view(&view, request, &mut lines_control!()).unwrap();
    let held = prepared.retained_bytes() as u64;
    assert!(held as usize > prepared.document_len());
    assert_eq!(view.owned.live(), held, "the account holds the state");
    assert_eq!(view.scratch.live(), 0, "no scratch outlives the call");
    let served =
        try_canonicalize_prepared_view(&view, request, &prepared, &mut lines_control!()).unwrap();
    assert_eq!(
        view.owned.live(),
        held,
        "serving the document admits nothing"
    );
    drop(prepared);
    let kept = view.owned.live();
    assert!(
        kept >= served.nquads().len() as u64 && kept < held,
        "the served document keeps its own charge and the state's header is released: {kept}"
    );
    drop(served);
    assert_eq!(view.owned.live(), 0, "the last holder releases it");

    // The state holds the document's own admission and its header's: the account
    // is one ceiling over both.
    let limited = |limit: u64| {
        let mut view = Recording::new(&dataset, u64::MAX, limit);
        Arc::get_mut(&mut view.owned).unwrap().shared = true;
        view.identified()
    };
    prepare_canon_view(&limited(held), request, &mut lines_control!())
        .expect("the exact size is admitted");
    let refused = prepare_canon_view(&limited(held - 1), request, &mut lines_control!());
    assert!(
        matches!(
            refused,
            Err(PreparedCanonError::View(ViewCanonError::Refused(
                CanonError::OwnedAdmission(Refused(_))
            )))
        ),
        "{refused:?}"
    );
}

// -----------------------------------------------------------------------------
// Every admission point of the RDFC-1.0 search refuses, typed and balanced.
// -----------------------------------------------------------------------------

/// Datasets that carry the RDFC search through each kind of storage: unique
/// first-degree hashes, equal hashes that need frames and permutations, nested
/// triple terms, composite literals, and many related hashes.
fn search_fixtures() -> Vec<(&'static str, Arc<RdfDataset>)> {
    let blank = |b: &mut RdfDatasetBuilder, label: &str| {
        b.intern_blank(label, BlankScope::DEFAULT).unwrap()
    };
    let mut ring = RdfDatasetBuilder::new();
    let p = ring.intern_iri("https://example.org/p").unwrap();
    let nodes: Vec<_> = (0..4).map(|k| blank(&mut ring, &format!("r{k}"))).collect();
    for (k, &node) in nodes.iter().enumerate() {
        ring.push_quad(node, p, nodes[(k + 1) % 4], None).unwrap();
    }

    let mut chains = RdfDatasetBuilder::new();
    let p = chains.intern_iri("https://example.org/p").unwrap();
    for k in 0..3 {
        let x = blank(&mut chains, &format!("x{k}"));
        let y = blank(&mut chains, &format!("y{k}"));
        let z = blank(&mut chains, &format!("z{k}"));
        chains.push_quad(x, p, y, None).unwrap();
        chains.push_quad(y, p, z, None).unwrap();
    }

    let mut nested = RdfDatasetBuilder::new();
    let s = nested.intern_iri("https://example.org/s").unwrap();
    let p = nested.intern_iri("https://example.org/p").unwrap();
    let a = blank(&mut nested, "a");
    let b = blank(&mut nested, "b");
    for (left, right) in [(a, b), (b, a)] {
        let mut term = nested.intern_triple(left, p, right).unwrap();
        for _ in 0..3 {
            term = nested.intern_triple(s, p, term).unwrap();
        }
        nested.push_quad(s, p, term, None).unwrap();
    }

    let mut composite = RdfDatasetBuilder::new();
    let q = composite.intern_iri("https://example.org/q").unwrap();
    let a = blank(&mut composite, "a");
    let b = blank(&mut composite, "b");
    for (holder, named) in [(a, "b"), (b, "a")] {
        let list = composite
            .intern_literal(RdfLiteral::typed(format!("[_:{named}]"), LIST))
            .unwrap();
        composite.push_quad(holder, q, list, None).unwrap();
    }

    let mut related = RdfDatasetBuilder::new();
    let a = blank(&mut related, "a");
    let b = blank(&mut related, "b");
    for k in 0..12 {
        let p = related
            .intern_iri(&format!("https://example.org/p/{k}"))
            .unwrap();
        related.push_quad(a, p, b, None).unwrap();
        related.push_quad(b, p, a, None).unwrap();
    }

    vec![
        ("ring", ring.freeze().unwrap()),
        ("twin chains", chains.freeze().unwrap()),
        ("nested triple terms", nested.freeze().unwrap()),
        ("composite literals", composite.freeze().unwrap()),
        ("related hashes", related.freeze().unwrap()),
        ("reifier", reifier()),
        ("mixed", mixed()),
    ]
}

/// The RDFC document or its SHA-256 digest, as comparable text.
fn rdfc_search(
    view: &Recording,
    digest: bool,
    control: &mut CanonicalizationControl<'_>,
) -> Result<String, CanonError<Refused>> {
    if digest {
        rdfc12::try_canonical_sha256_view(view, CanonHash::Sha256, control)
            .map(|digest| digest.to_hex())
    } else {
        rdfc12::try_canonicalize_view(view, CanonHash::Sha256, control)
            .map(|document| document.nquads().to_owned())
    }
}

/// With every admission option selected, refusing the scratch account's growth
/// number one, two, and so on up to its last refuses that run with the typed
/// provider refusal, finalizes one incomplete receipt, and leaves the account
/// at the level it started at. The neighbouring valid cases are the run that no
/// request refuses and the run under the exact limit: both return the bytes the
/// unconstrained run returns, and one byte less refuses.
#[test]
fn rdfc_search_admission_refuses_at_every_growth_and_returns_the_account() {
    let selected = quiet().with_rdfc_search_admission();
    for (name, data) in search_fixtures() {
        for digest in [false, true] {
            let at = format!("{name} digest={digest}");
            let measured = Recording::new(&data, u64::MAX, u64::MAX);
            let expected = rdfc_search(&measured, digest, &mut selected.fork())
                .unwrap_or_else(|error| panic!("{at}: {error}"));
            let growths = measured.scratch.growths.load(Ordering::Relaxed);
            assert!(growths > 0, "{at} charges its search");
            assert_eq!(
                measured.scratch.residual.load(Ordering::Relaxed),
                0,
                "{at} releases every charge on success"
            );

            for refused in 1..=growths {
                let view = Recording::new(&data, u64::MAX, u64::MAX);
                view.scratch.refuse_growth.store(refused, Ordering::Relaxed);
                let mut control = selected.fork();
                let outcome = rdfc_search(&view, digest, &mut control);
                assert!(
                    matches!(outcome, Err(CanonError::Read(Refused(_)))),
                    "{at} growth {refused} of {growths}: {outcome:?}"
                );
                assert_eq!(view.scratch.live(), 0, "{at} growth {refused}");
                // A refused reservation keeps refusing, including its own shrink,
                // so its last size is returned when the provider drops it: the
                // account itself is level, which `live` shows.
                assert_eq!(view.owned.live(), 0, "{at} growth {refused} owned");
                if refused == 1 {
                    assert!(
                        control.receipts().is_empty(),
                        "{at}: a refused receipt slot starts no run and records none"
                    );
                } else {
                    let [receipt] = control.receipts() else {
                        panic!("{at} growth {refused}: one receipt per refused run");
                    };
                    assert!(!receipt.completed, "{at} growth {refused}");
                }
            }

            let past = Recording::new(&data, u64::MAX, u64::MAX);
            past.scratch
                .refuse_growth
                .store(growths + 1, Ordering::Relaxed);
            assert_eq!(
                rdfc_search(&past, digest, &mut selected.fork()).unwrap(),
                expected,
                "{at} past its last growth"
            );

            let limit = measured.scratch.max();
            let exact = Recording::new(&data, limit, u64::MAX);
            assert_eq!(
                rdfc_search(&exact, digest, &mut selected.fork()).unwrap(),
                expected,
                "{at} at its exact limit"
            );
            let tight = Recording::new(&data, limit - 1, u64::MAX);
            assert!(
                matches!(
                    rdfc_search(&tight, digest, &mut selected.fork()),
                    Err(CanonError::Read(Refused(_)))
                ),
                "{at} one byte under its limit"
            );
            assert_eq!(tight.scratch.live(), 0, "{at} tight");

            // The default policy computes the same bytes with the options off.
            let plain = Recording::new(&data, u64::MAX, u64::MAX);
            assert_eq!(
                rdfc_search(&plain, digest, &mut quiet()).unwrap(),
                expected,
                "{at} bytes do not depend on the admission options"
            );
        }
    }
}

// -----------------------------------------------------------------------------
// A source that contradicts itself mid-run is refused, never a panic.
// -----------------------------------------------------------------------------

/// A symmetric ring whose members each carry an IRI object and a typed literal,
/// so the n-degree search runs and every kind of term is read again by it.
fn hostile_ring() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let q = b.intern_iri("https://example.org/q").unwrap();
    let v = b.intern_iri("https://example.org/v").unwrap();
    let x = b.intern_iri("https://example.org/x").unwrap();
    let nodes: Vec<_> = (0..4)
        .map(|k| {
            b.intern_blank(&format!("r{k}"), BlankScope::DEFAULT)
                .unwrap()
        })
        .collect();
    for (k, &node) in nodes.iter().enumerate() {
        let lit = b
            .intern_literal(RdfLiteral::typed("1", "https://example.org/dt"))
            .unwrap();
        b.push_quad(node, p, nodes[(k + 1) % 4], None).unwrap();
        b.push_quad(node, q, x, None).unwrap();
        b.push_quad(node, v, lit, None).unwrap();
    }
    b.freeze().unwrap()
}

fn flickering(data: &Arc<RdfDataset>, value: &TermValue, mode: Hostile, after: usize) -> Recording {
    let target = data
        .term_id_by_value(value)
        .unwrap()
        .expect("the term is present");
    let mut view = Recording::new(data, u64::MAX, u64::MAX);
    view.flicker = Some(Flicker {
        target,
        mode,
        after,
        reads: AtomicUsize::new(0),
        latched: AtomicBool::new(false),
        forgets: false,
    });
    view
}

/// A predicate or a datatype that reads as a blank node is a source that
/// contradicts itself, refused as such. The neighbouring valid case is the same
/// run whose terms keep reading as they are: it returns the document.
#[test]
fn a_predicate_or_datatype_that_reads_as_a_blank_node_is_refused() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();
    let expected = rdfc_search(
        &Recording::new(&data, u64::MAX, u64::MAX),
        false,
        &mut selected.fork(),
    )
    .unwrap();
    for (name, value) in [
        ("predicate", TermValue::Iri("https://example.org/p".into())),
        ("datatype", TermValue::Iri("https://example.org/dt".into())),
    ] {
        for digest in [false, true] {
            let view = flickering(&data, &value, Hostile::Blank, 0);
            let outcome = rdfc_search(&view, digest, &mut selected.fork());
            assert!(
                matches!(outcome, Err(CanonError::SourceInconsistent)),
                "{name} digest={digest}: {outcome:?}"
            );
            assert_eq!(view.scratch.live(), 0, "{name} returns its account");
        }
    }
    let steady = flickering(
        &data,
        &TermValue::Iri("https://example.org/p".into()),
        Hostile::Blank,
        usize::MAX,
    );
    assert_eq!(
        rdfc_search(&steady, false, &mut selected.fork()).unwrap(),
        expected
    );
}

/// Whichever read a term turns hostile at, the run returns the document, a typed
/// refusal or `SourceInconsistent`; it never panics. A refusal occurs, and a
/// read past the last one changes nothing.
#[test]
fn a_term_that_turns_hostile_mid_run_never_panics_the_search() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();
    let expected = rdfc_search(
        &Recording::new(&data, u64::MAX, u64::MAX),
        false,
        &mut selected.fork(),
    )
    .unwrap();
    let blank = |k: usize| TermValue::Blank {
        label: format!("r{k}"),
        scope: BlankScope::DEFAULT,
    };
    let cases = [
        (
            TermValue::Iri("https://example.org/x".into()),
            Hostile::Blank,
        ),
        (
            TermValue::Iri("https://example.org/q".into()),
            Hostile::Blank,
        ),
        (blank(0), Hostile::Unresolvable),
        (blank(2), Hostile::Unresolvable),
        (blank(1), Hostile::Blank),
    ];
    let mut inconsistent = 0;
    for (value, mode) in cases {
        for after in 0..64 {
            let view = flickering(&data, &value, mode, after);
            match rdfc_search(&view, false, &mut selected.fork()) {
                // A source that lies from its first read is a different, consistent graph.
                Ok(document) if after == 63 => {
                    assert_eq!(document, expected, "{value:?} {mode:?}: past the last read");
                }
                Ok(_) | Err(CanonError::Read(Refused(_))) => {}
                Err(CanonError::SourceInconsistent) => inconsistent += 1,
                Err(other) => panic!("{value:?} {mode:?} after {after}: {other:?}"),
            }
            assert_eq!(view.scratch.live(), 0, "{value:?} after {after}");
        }
    }
    assert!(inconsistent > 0, "a contradicting term is refused as such");
}

// -----------------------------------------------------------------------------
// The state option's own charge, and the receipt's.
// -----------------------------------------------------------------------------

/// A ring long enough that the frame stack outgrows its inline slots; the
/// canonicalization unit tests assert that this depth is reached.
fn long_ring() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let nodes: Vec<_> = (0..12)
        .map(|k| {
            b.intern_blank(&format!("r{k}"), BlankScope::DEFAULT)
                .unwrap()
        })
        .collect();
    for (k, &node) in nodes.iter().enumerate() {
        b.push_quad(node, p, nodes[(k + 1) % 12], None).unwrap();
    }
    b.freeze().unwrap()
}

/// The largest single scratch reservation a run asks for. Under `Recording::new`
/// the provider's maximum is per reservation, so the receipt's own small
/// reservation never adds to the search's.
fn peak(data: &Arc<RdfDataset>, control: &CanonicalizationControl<'_>) -> u64 {
    let view = Recording::new(data, u64::MAX, u64::MAX);
    rdfc_search(&view, false, &mut control.fork()).unwrap();
    view.scratch.max()
}

/// Selecting the search state charges the permutation, frame and path storage
/// the three older options leave to the provider: the largest search
/// reservation rises, the run succeeds at that size and is refused one byte
/// under it, and the older options alone still succeed under it. The receipt's
/// reservation is separate and far smaller, so none of this can come from it.
#[test]
fn the_search_state_option_charges_what_the_older_options_do_not() {
    let older = quiet()
        .with_rdfc_issuer_admission()
        .with_rdfc_position_path_admission()
        .with_rdfc_related_inventory_admission();
    let all = quiet().with_rdfc_search_admission();
    let mut fixtures = search_fixtures();
    fixtures.push(("long ring", long_ring()));
    for (name, data) in fixtures {
        if !matches!(name, "ring" | "twin chains" | "long ring") {
            continue;
        }
        let expected = rdfc_search(
            &Recording::new(&data, u64::MAX, u64::MAX),
            false,
            &mut quiet(),
        )
        .unwrap();
        let (before, after) = (peak(&data, &older), peak(&data, &all));
        assert!(
            after > before,
            "{name}: the state is charged ({before} < {after})"
        );

        let exact = Recording::new(&data, after, u64::MAX);
        assert_eq!(
            rdfc_search(&exact, false, &mut all.fork()).unwrap(),
            expected,
            "{name} at its peak"
        );
        let tight = Recording::new(&data, after - 1, u64::MAX);
        assert!(
            matches!(
                rdfc_search(&tight, false, &mut all.fork()),
                Err(CanonError::Read(Refused(_)))
            ),
            "{name} one byte under its peak"
        );
        assert_eq!(tight.scratch.live(), 0, "{name} returns its account");
        let relaxed = Recording::new(&data, after - 1, u64::MAX);
        assert_eq!(
            rdfc_search(&relaxed, false, &mut older.fork()).unwrap(),
            expected,
            "{name}: the older options do not charge the state"
        );
    }
}

/// With the state option the receipt's slot is reserved on the view before the
/// run starts: a refusal there starts no run and records no receipt, earlier
/// receipts stay, and the same call with the provider willing records one.
#[test]
fn a_refused_receipt_slot_starts_no_run_and_keeps_earlier_receipts() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();
    let mut control = selected.fork();
    rdfc_search(
        &Recording::new(&data, u64::MAX, u64::MAX),
        false,
        &mut control,
    )
    .unwrap();
    assert_eq!(control.receipts().len(), 1);

    let view = Recording::new(&data, u64::MAX, u64::MAX);
    view.scratch.refuse_growth.store(1, Ordering::Relaxed);
    let outcome = rdfc_search(&view, false, &mut control);
    assert!(
        matches!(outcome, Err(CanonError::Read(Refused(_)))),
        "{outcome:?}"
    );
    assert_eq!(
        control.receipts().len(),
        1,
        "no receipt for a run that never began"
    );
    assert_eq!(view.scratch.live(), 0);

    let willing = Recording::new(&data, u64::MAX, u64::MAX);
    rdfc_search(&willing, false, &mut control).unwrap();
    assert_eq!(control.receipts().len(), 2);
    assert_eq!(
        willing.scratch.live(),
        0,
        "the slot is returned with the run"
    );
}

// -----------------------------------------------------------------------------
// The two refusals no ordinary source reaches.
// -----------------------------------------------------------------------------

/// Two symmetric blanks that each hold a composite literal naming the other, and
/// a third blank of the same label length that appears in no statement.
fn composite_with_orphan() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let q = b.intern_iri("https://example.org/q").unwrap();
    let a = b.intern_blank("a", BlankScope::DEFAULT).unwrap();
    let bb = b.intern_blank("b", BlankScope::DEFAULT).unwrap();
    b.intern_blank("c", BlankScope::DEFAULT).unwrap();
    for (holder, named) in [(a, "b"), (bb, "a")] {
        let list = b
            .intern_literal(RdfLiteral::typed(format!("[_:{named}]"), LIST))
            .unwrap();
        b.push_quad(holder, q, list, None).unwrap();
    }
    b.freeze().unwrap()
}

/// A composite literal that, when read again, names a blank of the same length
/// that the search never issued is refused as `SourceInconsistent`, never
/// written. A literal that keeps naming the blank it named returns the document.
#[test]
fn a_composite_literal_naming_an_unissued_blank_is_refused() {
    let data = composite_with_orphan();
    let selected = quiet().with_rdfc_search_admission();
    let expected = rdfc_search(
        &Recording::new(&data, u64::MAX, u64::MAX),
        false,
        &mut selected.fork(),
    )
    .unwrap();
    let literal = TermValue::Literal {
        lexical_form: "[_:b]".into(),
        datatype: LIST.into(),
        language: None,
        direction: None,
    };
    let mut inconsistent = 0;
    for after in 0..64 {
        let view = flickering(&data, &literal, Hostile::Lexical("[_:c]"), after);
        let mut control = selected.fork();
        match rdfc_search(&view, false, &mut control) {
            Ok(document) if after == 63 => assert_eq!(document, expected, "past the last read"),
            Ok(_) | Err(CanonError::Read(Refused(_))) => {}
            Err(CanonError::SourceInconsistent) => {
                let [receipt] = control.receipts() else {
                    panic!("after {after}: one receipt");
                };
                assert!(!receipt.completed);
                if receipt.phase == CanonPhase::Output {
                    inconsistent += 1;
                }
            }
            Err(other) => panic!("after {after}: {other:?}"),
        }
        assert_eq!(view.scratch.live(), 0, "after {after}");
    }
    assert!(
        inconsistent > 0,
        "an unissued blank is refused during output"
    );
}

/// A view that reports a failed read once and then forgets it breaks the
/// contract that the failure is sticky; the run refuses as `SourceInconsistent`
/// rather than panic. The neighbouring valid view keeps the failure and the run
/// returns it as the provider's own refusal.
#[test]
fn a_not_ready_term_with_no_latched_failure_is_refused_not_a_panic() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();
    let target = TermValue::Blank {
        label: "r1".into(),
        scope: BlankScope::DEFAULT,
    };
    let (mut forgotten, mut kept) = (0, 0);
    for after in 0..64 {
        let mut view = flickering(&data, &target, Hostile::Unresolvable, after);
        view.flicker.as_mut().unwrap().forgets = true;
        if matches!(
            rdfc_search(&view, false, &mut selected.fork()),
            Err(CanonError::SourceInconsistent)
        ) {
            forgotten += 1;
        }
        let sticky = flickering(&data, &target, Hostile::Unresolvable, after);
        match rdfc_search(&sticky, false, &mut selected.fork()) {
            Err(CanonError::SourceInconsistent) => panic!("a sticky failure is the provider's"),
            Err(CanonError::Read(Refused(0))) => kept += 1,
            _ => {}
        }
    }
    assert!(
        forgotten > 0,
        "a forgotten failure is refused as inconsistent"
    );
    assert!(kept > 0, "a kept failure is returned as the provider's own");
}

// -----------------------------------------------------------------------------
// Preparation admits its receipt slot like the direct entries.
// -----------------------------------------------------------------------------

/// Preparing a state and serving from it are RDFC runs, so under the state
/// option each reserves its receipt slot on the view first: a refusal there
/// starts no run and records no receipt, and a willing provider records one.
#[test]
fn a_refused_receipt_slot_refuses_preparation_and_reuse_without_a_receipt() {
    let data = hostile_ring();
    let request = CanonRequest::new(CanonHash::Sha256, CanonPresentation::Overlay);
    let selected = quiet().with_rdfc_search_admission();

    let mut control = selected.fork();
    let view = identified(&data);
    view.scratch.refuse_growth.store(1, Ordering::Relaxed);
    let refused = prepare_canon_view(&view, request, &mut control);
    assert!(
        matches!(
            refused,
            Err(PreparedCanonError::View(ViewCanonError::Refused(
                CanonError::Read(Refused(_))
            )))
        ),
        "{:?}",
        refused.map(|_| ())
    );
    assert!(control.receipts().is_empty(), "no receipt without a run");
    assert_eq!(view.scratch.live(), 0);

    let willing = identified(&data);
    let prepared = prepare_canon_view(&willing, request, &mut control).unwrap();
    assert_eq!(control.receipts().len(), 1);
    assert_eq!(
        willing.scratch.live(),
        0,
        "the slot is returned with the run"
    );

    let reuse = identified(&data);
    reuse.scratch.refuse_growth.store(1, Ordering::Relaxed);
    let refused = try_canonicalize_prepared_view(&reuse, request, &prepared, &mut control);
    assert!(
        matches!(
            refused,
            Err(PreparedCanonError::View(ViewCanonError::Refused(
                CanonError::Read(Refused(_))
            )))
        ),
        "{:?}",
        refused.map(|_| ())
    );
    assert_eq!(
        control.receipts().len(),
        1,
        "the refused reuse records none"
    );
    try_canonicalize_prepared_view(&identified(&data), request, &prepared, &mut control).unwrap();
    assert_eq!(control.receipts().len(), 2);
}

// -----------------------------------------------------------------------------
// The receipt's charge is returned before the receipt is final.
// -----------------------------------------------------------------------------

/// A provider that refuses the shrink returning the receipt's charge turns an
/// otherwise successful run into the provider's own refusal, and the receipt
/// records the run as not completed; the account still ends level once the grant
/// drops. The willing provider returns the document and a completed receipt.
#[test]
fn a_refused_return_of_the_receipt_charge_is_the_runs_typed_refusal() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();

    let willing = Recording::new(&data, u64::MAX, u64::MAX);
    let mut control = selected.fork();
    let expected = rdfc_search(&willing, false, &mut control).unwrap();
    let [receipt] = control.receipts() else {
        panic!("one receipt per run");
    };
    assert!(receipt.completed, "the willing provider completes the run");
    let shrinks = willing.scratch.shrinks.load(Ordering::Relaxed);
    assert!(shrinks > 0);

    // The receipt's charge is the last thing a run returns, so it is the last
    // shrink the provider sees.
    let view = Recording::new(&data, u64::MAX, u64::MAX);
    view.scratch.refuse_shrink.store(shrinks, Ordering::Relaxed);
    let mut control = selected.fork();
    let outcome = rdfc_search(&view, false, &mut control);
    assert!(
        matches!(outcome, Err(CanonError::Read(Refused(_)))),
        "{outcome:?} for {expected}"
    );
    let [receipt] = control.receipts() else {
        panic!("one receipt per run");
    };
    assert!(
        !receipt.completed,
        "a refused return is not a completed run"
    );
    assert_eq!(view.scratch.live(), 0, "the grant returns whole on drop");
}

// -----------------------------------------------------------------------------
// A reused control is charged no more than a fresh one.
// -----------------------------------------------------------------------------

/// The largest summed reservation of one run under the state option on `control`.
fn receipt_peak(data: &Arc<RdfDataset>, control: &mut CanonicalizationControl<'_>) -> u64 {
    let view = Recording::with_shared_limit(data, u64::MAX);
    rdfc_search(&view, false, control).unwrap();
    view.scratch.max()
}

/// A control already holding receipts with spare capacity is charged one slot,
/// not its history, so a ceiling a fresh control passes is passed by it too. A
/// control whose receipt vector is full is charged the growth, which is more
/// than a spare slot; a refused growth leaves its receipts as they were.
#[test]
fn a_reused_control_is_charged_no_more_than_a_fresh_one() {
    let data = hostile_ring();
    let selected = quiet().with_rdfc_search_admission();
    let held = |runs: usize| {
        let mut control = selected.fork();
        for _ in 0..runs {
            rdfc_search(
                &Recording::new(&data, u64::MAX, u64::MAX),
                false,
                &mut control,
            )
            .unwrap();
        }
        control
    };
    let fresh = receipt_peak(&data, &mut selected.fork());
    // Five receipts leave a capacity of eight; four fill a capacity of four.
    let spare = receipt_peak(&data, &mut held(5));
    let full = receipt_peak(&data, &mut held(4));
    assert!(spare <= fresh, "history is not charged ({spare} > {fresh})");
    assert!(full > spare, "growth is charged ({full} <= {spare})");

    for (name, runs, peak) in [("spare", 5, spare), ("full", 4, full)] {
        let mut control = held(runs);
        let exact = Recording::with_shared_limit(&data, peak);
        rdfc_search(&exact, false, &mut control).unwrap();
        assert_eq!(control.receipts().len(), runs + 1, "{name}");
        assert_eq!(
            exact.scratch.live(),
            0,
            "{name}: a reused run returns its charge"
        );
        let mut control = held(runs);
        let tight = Recording::with_shared_limit(&data, peak - 1);
        assert!(
            matches!(
                rdfc_search(&tight, false, &mut control),
                Err(CanonError::Read(Refused(_)))
            ),
            "{name} one byte under"
        );
        assert_eq!(tight.scratch.live(), 0, "{name}");

        // A refused slot or growth, before the run starts, leaves the receipts as
        // they were.
        let mut control = held(runs);
        let view = Recording::new(&data, u64::MAX, u64::MAX);
        view.scratch.refuse_growth.store(1, Ordering::Relaxed);
        assert!(matches!(
            rdfc_search(&view, false, &mut control),
            Err(CanonError::Read(Refused(_)))
        ));
        assert_eq!(
            control.receipts().len(),
            runs,
            "{name}: a refusal adds none"
        );
    }
}
