// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! An RDFC-1.0 canonical state kept between calls over the same snapshot.
//!
//! Most of the work of one canonical run goes into the label of each blank node
//! and the order of the lines. A [`PreparedCanon`] keeps exactly those two
//! results, so a later document or digest run over the same snapshot only spells
//! each line from the view again. It is built under the source's owned account,
//! like [`Canonicalized`], and the caller decides when it is dropped.

use purrdf_hash::hex::Digest32;
use purrdf_hash::sha2::Sha256;
use purrdf_lex::allocation::{Admission, Memory, SharedOwned, StorageError};

use super::control::{SearchRequest, SearchRun};
use super::order::{self, Retained};
use super::ownership::SourceGrant;
use super::{
    BlankRender, CANON_PREFIX, CanonError, CanonHash, CanonOutput, CanonPhase, CanonPresentation,
    CanonScope, CanonSelection, CanonState, CanonicalizationControl, Canonicalized, IdIssuer, Leaf,
    LeafKind, ViewCanonError, graph_scope, output, rendering, result,
};
use crate::content_store::ContentDigest;
use crate::dataset_view::{
    ContentIdentified, DatasetView, DrainFailure, FallibleDatasetView, TermGuard, ViewTermId,
    checkpointed_drain,
};
use crate::ir::dataset::TermRef;
use purrdf_lex::term_syntax::write_blank;

/// What an RDFC-1.0 canonical run computes: the blank-label hash, the
/// presentation and the scope.
///
/// A [`PreparedCanon`] is built for one request and refused for any other, so the
/// same value is given to the call that prepares and to every call that reuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CanonRequest<'a> {
    /// The blank-label hash algorithm.
    pub hash: CanonHash,
    /// How the statement layer is spelled.
    pub presentation: CanonPresentation,
    /// The named graph to canonicalize, by its exact IRI, or `None` for the whole
    /// dataset.
    pub graph: Option<&'a str>,
}

impl<'a> CanonRequest<'a> {
    /// The whole dataset under `hash` and `presentation`.
    #[must_use]
    pub const fn new(hash: CanonHash, presentation: CanonPresentation) -> Self {
        Self {
            hash,
            presentation,
            graph: None,
        }
    }

    /// The same request restricted to one named graph, selected by its exact IRI.
    #[must_use]
    pub const fn in_graph(mut self, graph: &'a str) -> Self {
        self.graph = Some(graph);
        self
    }

    const fn search(self, output: CanonOutput) -> SearchRequest<'a> {
        SearchRequest::rdfc(self.hash, self.presentation, self.graph, output)
    }
}

/// The key component in which a [`PreparedCanon`] differs from the request and
/// view it was presented with. A state is never rebuilt and never reused under a
/// key it was not built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreparedRefusal {
    /// The state was prepared under a different blank-label hash.
    Hash,
    /// The state was prepared under a different presentation.
    Presentation,
    /// The state was prepared for a different scope: the whole dataset, or
    /// another named graph.
    Selection,
    /// The view's content identity is not the one the state was prepared from.
    Snapshot,
}

impl std::fmt::Display for PreparedRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Hash => "the prepared canonical state was built under another label hash",
            Self::Presentation => {
                "the prepared canonical state was built under another presentation"
            }
            Self::Selection => "the prepared canonical state was built for another scope",
            Self::Snapshot => "the prepared canonical state was built from another snapshot",
        })
    }
}

impl std::error::Error for PreparedRefusal {}

impl purrdf_hash::error::StructuredError for PreparedRefusal {
    purrdf_hash::error_visit! {
        Hash => "canonical-prepared-hash" {},
        Presentation => "canonical-prepared-presentation" {},
        Selection => "canonical-prepared-selection" {},
        Snapshot => "canonical-prepared-snapshot" {},
    }
}

/// Why preparing or reusing a [`PreparedCanon`] failed.
///
/// `E` and `Ev` are the view's [`FallibleDatasetView`] error and evidence; `I`
/// is its [`ContentIdentified::IdentityError`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreparedCanonError<E, Ev, I> {
    /// The state does not belong to this request and view. Nothing was computed
    /// and nothing was spelled.
    Mismatch(PreparedRefusal),
    /// The view could not produce its content identity, so nothing can be bound
    /// to it.
    Identity(I),
    /// The refusal of the matching entry that takes no prepared state, or a
    /// failed checkpoint of the view.
    View(ViewCanonError<E, Ev>),
}

impl<E: std::fmt::Display, Ev: std::fmt::Debug, I: std::fmt::Display> std::fmt::Display
    for PreparedCanonError<E, Ev, I>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mismatch(refusal) => refusal.fmt(f),
            Self::Identity(error) => write!(f, "the view has no content identity: {error}"),
            Self::View(error) => error.fmt(f),
        }
    }
}

impl<E, Ev, I> std::error::Error for PreparedCanonError<E, Ev, I>
where
    E: std::error::Error + 'static,
    Ev: std::fmt::Debug + 'static,
    I: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mismatch(refusal) => Some(refusal),
            Self::Identity(error) => Some(error),
            Self::View(error) => Some(error),
        }
    }
}

/// The `Result` of a prepared entry over `D`.
type PreparedResult<D, T> = Result<
    T,
    PreparedCanonError<
        <D as FallibleDatasetView>::Error,
        <D as FallibleDatasetView>::Evidence,
        <D as ContentIdentified>::IdentityError,
    >,
>;

/// A refusal inside one checkpointed drain, before the view's checkpoints
/// are known.
enum Refusal<R, I> {
    Canon(CanonError<R>),
    Mismatch(PreparedRefusal),
    Identity(I),
}

/// The `Result` of work inside a prepared entry's drain over `D`.
type Drained<D, T> =
    Result<T, Refusal<<D as DatasetView>::ReadError, <D as ContentIdentified>::IdentityError>>;

impl<R, I> From<CanonError<R>> for Refusal<R, I> {
    fn from(error: CanonError<R>) -> Self {
        Self::Canon(error)
    }
}

impl<R, I> From<StorageError> for Refusal<R, I> {
    fn from(error: StorageError) -> Self {
        Self::Canon(CanonError::Storage(error))
    }
}

/// A failed checkpoint takes precedence over the refusal inside the drain, as
/// on every fault-aware entry.
fn settle<T, E, Ev, I>(
    drained: Result<Result<T, Refusal<E, I>>, DrainFailure<E, Ev>>,
) -> Result<T, PreparedCanonError<E, Ev, I>> {
    match drained {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(Refusal::Canon(error))) => {
            Err(PreparedCanonError::View(ViewCanonError::Refused(error)))
        }
        Ok(Err(Refusal::Mismatch(refusal))) => Err(PreparedCanonError::Mismatch(refusal)),
        Ok(Err(Refusal::Identity(error))) => Err(PreparedCanonError::Identity(error)),
        Err(failure) => Err(PreparedCanonError::View(failure.into())),
    }
}

const fn storage_refusal<E, Ev, I>(cause: StorageError) -> PreparedCanonError<E, Ev, I> {
    PreparedCanonError::View(ViewCanonError::Refused(CanonError::Storage(cause)))
}

/// Everything a state is bound to. The snapshot is the view's own identity.
#[derive(Debug)]
struct Key {
    hash: CanonHash,
    presentation: CanonPresentation,
    selection: CanonSelection,
    snapshot: Digest32,
}

impl Key {
    /// The first request component in which `request` differs from this key.
    fn check_request(&self, request: CanonRequest<'_>) -> Result<(), PreparedRefusal> {
        if self.hash != request.hash {
            return Err(PreparedRefusal::Hash);
        }
        if self.presentation != request.presentation {
            return Err(PreparedRefusal::Presentation);
        }
        let same = match (&self.selection, request.graph) {
            (CanonSelection::Dataset, None) => true,
            (CanonSelection::NamedGraph(iri), Some(graph)) => iri == graph,
            _ => false,
        };
        if same {
            Ok(())
        } else {
            Err(PreparedRefusal::Selection)
        }
    }
}

/// The issued label of every blank node: ids ascending, where each label
/// starts in the issuer's arena, and the arena itself, in issuance order.
struct Labels<Id> {
    ids: Vec<Id>,
    starts: Vec<usize>,
    text: String,
}

impl<Id: ViewTermId> Labels<Id> {
    const fn empty() -> Self {
        Self {
            ids: Vec::new(),
            starts: Vec::new(),
            text: String::new(),
        }
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    /// The label of `id` without `_:`, if one was issued to it.
    fn get(&self, id: Id) -> Option<&str> {
        let at = self.ids.binary_search(&id).ok()?;
        Some(&self.text[IdIssuer::<Id>::label_range(CANON_PREFIX, &self.text, self.starts[at])])
    }

    /// Every blank node and the range of its label in the arena, ascending by id.
    fn iter(&self) -> impl Iterator<Item = (Id, std::ops::Range<usize>)> + '_ {
        self.ids.iter().zip(&self.starts).map(|(&id, &start)| {
            (
                id,
                IdIssuer::<Id>::label_range(CANON_PREFIX, &self.text, start),
            )
        })
    }
}

/// The kept fields, bound to one key.
struct Fields<Id> {
    key: Key,
    labels: Labels<Id>,
    lines: Retained<Id>,
    /// Bytes admitted to the source's owned account for this state.
    admitted: usize,
}

/// An RDFC-1.0 canonical state kept for reuse: the label of every blank node and
/// the canonical lines in document order, for one snapshot, label hash,
/// presentation and scope.
///
/// A document, SHA-256 or BLAKE3 run against it ([`try_canonicalize_prepared_view`],
/// [`try_digest_prepared_view`], [`try_blake3_prepared_view`]) returns exactly the
/// bytes, labels and digests of the matching entry that takes no state, without
/// repeating the label search, the symbol discovery or the ranking.
///
/// The state is retained memory. It is admitted to the source's owned account
/// when it is built, so a bounded source can refuse it, and the account is
/// released when the last clone is dropped. Cloning shares one immutable payload.
///
/// [`retained_bytes`](Self::retained_bytes) is at most
/// `4W + (I + 8)S + 16(G + R) + (I + 8)B + T` plus a header of fixed size, where
///
/// * `I` is the size in bytes of the view's term identifier `Id`;
/// * `W` is the number of rank words: one per symbol occurrence in the canonical
///   document plus one per line;
/// * `S` is the number of distinct symbols (the distinct leaf terms of the
///   document and the fixed tokens it uses);
/// * `G` is the number of symbols whose text is 2^27 - 1 bytes or longer and `R`
///   the number of literals whose lexical form names a blank node and is
///   rewritten with its label;
/// * `B` is the number of blank nodes;
/// * `T` is the bytes of label text plus the bytes of rewritten literal text.
///
/// Every array is reserved at its exact length, so there is no capacity slack.
/// For data without triple terms each line has at most four leaves, so
/// `W <= 5L` and `S <= 4L + 6` for `L` lines, and the first two terms are at
/// most `(20 + 4(I + 8))L + 6(I + 8)`: 68 bytes per line for a four-byte
/// identifier and 84 for an eight-byte one.
#[derive(Clone)]
pub struct PreparedCanon<Id = crate::TermId> {
    payload: SharedOwned<Fields<Id>>,
}

impl<Id: ViewTermId> std::fmt::Debug for PreparedCanon<Id> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedCanon")
            .field("key", &self.payload.key)
            .field("lines", &self.payload.lines.lines())
            .field("blank_nodes", &self.payload.labels.len())
            .field("retained_bytes", &self.payload.admitted)
            .finish()
    }
}

impl<Id: ViewTermId> PreparedCanon<Id> {
    /// The number of canonical lines the state reproduces.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.payload.lines.lines()
    }

    /// The number of blank nodes the state holds a label for.
    #[must_use]
    pub fn blank_count(&self) -> usize {
        self.payload.labels.len()
    }

    /// The length in bytes of the canonical document the state reproduces.
    #[must_use]
    pub fn document_len(&self) -> usize {
        self.payload.lines.total()
    }

    /// Bytes admitted to the source's owned account for this state, including
    /// its shared header. Released when the last clone is dropped.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.payload.admitted
    }
}

/// Builds a state under the source's owned account.
struct Builder<Id, E> {
    key: Key,
    labels: Labels<Id>,
    lines: Retained<Id>,
    grant: SourceGrant<E>,
}

impl<Id: ViewTermId, E: Send + Sync + 'static> Builder<Id, E> {
    fn new<D: DatasetView<Id = Id, ReadError = E>>(
        view: &D,
        request: CanonRequest<'_>,
        snapshot: Digest32,
    ) -> Result<Self, CanonError<E>> {
        let mut grant = SourceGrant::new(view)?;
        let selection = match request.graph {
            None => CanonSelection::Dataset,
            Some(iri) => CanonSelection::NamedGraph(grant.memory(|memory| memory.string(iri))?),
        };
        Ok(Self {
            key: Key {
                hash: request.hash,
                presentation: request.presentation,
                selection,
                snapshot,
            },
            labels: Labels::empty(),
            lines: Retained::empty(),
            grant,
        })
    }

    /// Keep the labels `issuer` issued.
    fn labels(&mut self, issuer: &IdIssuer<Id>) -> Result<(), CanonError<E>> {
        let labels = &mut self.labels;
        self.grant.memory(|memory| {
            labels.ids = memory.collect(issuer.issued.keys().copied())?;
            labels.ids.sort_unstable();
            // INVARIANT: every id was read from the map's own keys.
            labels.starts = memory.collect(labels.ids.iter().map(|id| issuer.issued[id]))?;
            memory.reserve_string(&mut labels.text, issuer.text.len())?;
            memory.push_str(&mut labels.text, &issuer.text)
        })
    }

    /// Keep what spelling `ordered` again needs.
    fn lines(&mut self, ordered: &order::Ordered<Id>) -> Result<(), CanonError<E>> {
        self.lines = self
            .grant
            .memory(|memory| Retained::capture(ordered, memory))?;
        Ok(())
    }

    fn finish(
        self,
        stop: Option<&dyn crate::StopSignal>,
    ) -> Result<PreparedCanon<Id>, CanonError<E>> {
        let Self {
            key,
            labels,
            lines,
            mut grant,
        } = self;
        let header = SharedOwned::<Fields<Id>>::allocation_layout::<SourceGrant<E>>().size();
        grant.memory(|memory| memory.add_bytes(header))?;
        super::check_stop(stop).map_err(CanonError::with_read_error)?;
        let fields = Fields {
            key,
            labels,
            lines,
            admitted: grant.live(),
        };
        SharedOwned::try_from_admitted(fields, grant)
            .map(|payload| PreparedCanon { payload })
            .map_err(|_| CanonError::Storage(StorageError::AllocationFailed))
    }
}

/// Run the label search and the line ordering of `view` once, under `request`,
/// and keep both, so that later document and digest runs over the same snapshot
/// do not repeat them.
///
/// The state is bound to `request` and to the view's
/// [`ContentIdentified::content_identity`], which this call reads and a view may
/// compute on first request. It is admitted to the source's owned account, like
/// [`Canonicalized`], and released when its last clone is dropped. The run is
/// recorded as one receipt with the configuration of the matching document
/// entry ([`CanonOutput::Document`]) and its search work; nothing is spelled,
/// hashed or published. The stop signal is polled once before the identity is
/// read and then as the matching document entry polls it up to its first spelled
/// line, and twice before the state is published.
///
/// The identity must bind the view's assignment of term identifiers, not only its
/// content, because the state keeps identifiers. Where a view presents other data
/// under the identity a state is bound to, a reusing run refuses with
/// [`CanonError::SourceInconsistent`] when a term it reads has another kind or
/// length than the one recorded.
///
/// # Errors
/// [`PreparedCanonError::Identity`] when the view cannot produce its identity;
/// [`PreparedCanonError::View`] with exactly the refusals of
/// [`try_canonicalize_flat_view`](super::try_canonicalize_flat_view),
/// [`try_canonicalize_view`](super::try_canonicalize_view) or their graph forms,
/// by `request`, including [`CanonError::OwnedWorkspaceUnavailable`] and
/// [`CanonError::OwnedAdmission`] for an owned account that cannot hold the state.
pub fn prepare_canon_view<D: FallibleDatasetView + ContentIdentified>(
    view: &D,
    request: CanonRequest<'_>,
    control: &mut CanonicalizationControl<'_>,
) -> PreparedResult<D, PreparedCanon<D::Id>> {
    control.run(
        request.search(CanonOutput::Document),
        storage_refusal,
        |run| {
            settle(checkpointed_drain(view, |view| {
                prepare_run(view, request, run)
            }))
        },
    )
}

fn prepare_run<D: DatasetView + ContentIdentified>(
    view: &D,
    request: CanonRequest<'_>,
    run: &SearchRun<'_>,
) -> Drained<D, PreparedCanon<D::Id>> {
    run.check_stop().map_err(|_| CanonError::Stopped)?;
    let snapshot = view.content_identity().map_err(Refusal::Identity)?;
    let scope = match request.graph {
        None => Some(CanonScope::Dataset),
        Some(graph) => graph_scope(view, graph),
    };
    let prepared = match scope {
        Some(scope) => CanonState::new(view, scope, request.presentation, request.hash, run)
            .prepare(request, snapshot),
        None => {
            run.phase(CanonPhase::Output);
            Builder::new(view, request, snapshot)?.finish(run.stop())
        }
    };
    Ok(prepared?)
}

/// The state `prepared` holds, once the request and the view's identity have been
/// checked against its key: the request first, so a request it was not built for
/// is refused before the identity is read.
fn bound<'a, D: DatasetView + ContentIdentified>(
    view: &'a D,
    request: CanonRequest<'_>,
    prepared: &PreparedCanon<D::Id>,
    run: &'a SearchRun<'a>,
) -> Drained<D, CanonState<'a, D>> {
    run.check_stop().map_err(|_| CanonError::Stopped)?;
    let key = &prepared.payload.key;
    key.check_request(request).map_err(Refusal::Mismatch)?;
    if view.content_identity().map_err(Refusal::Identity)? != key.snapshot {
        return Err(Refusal::Mismatch(PreparedRefusal::Snapshot));
    }
    // The scope is not read again: the state already holds the selected lines.
    Ok(CanonState::new(
        view,
        CanonScope::Dataset,
        request.presentation,
        request.hash,
        run,
    ))
}

/// The canonical document of `view` from a [`PreparedCanon`]: the bytes, labels
/// and presentation of the matching entry that takes no state
/// ([`try_canonicalize_flat_view`](super::try_canonicalize_flat_view),
/// [`try_canonicalize_view`](super::try_canonicalize_view) and their graph forms,
/// by `request`).
///
/// The label search, symbol discovery and ranking are not repeated; each line is
/// spelled from the view again. The receipt states the configuration of the
/// matching entry, charged search work of zero and, on success, phase
/// [`CanonPhase::Output`]. The stop signal is polled once at the start, once per
/// line, once per label and twice before the document is published.
///
/// # Errors
/// [`PreparedCanonError::Mismatch`] naming the first of hash, presentation,
/// scope and snapshot in which `prepared` differs from `request` and `view`,
/// before any canonical work; [`PreparedCanonError::Identity`] when the view
/// cannot produce its identity; [`PreparedCanonError::View`] with the output
/// refusals of the matching entry ([`CanonError::Stopped`], the owned-account
/// refusals, a failed checkpoint), and [`CanonError::SourceInconsistent`] when
/// the view presents a term with another kind or length than the one recorded.
pub fn try_canonicalize_prepared_view<D: FallibleDatasetView + ContentIdentified>(
    view: &D,
    request: CanonRequest<'_>,
    prepared: &PreparedCanon<D::Id>,
    control: &mut CanonicalizationControl<'_>,
) -> PreparedResult<D, Canonicalized<D::Id>> {
    control.run(
        request.search(CanonOutput::Document),
        storage_refusal,
        |run| {
            settle(checkpointed_drain(view, |view| {
                Ok(bound(view, request, prepared, run)?.document_prepared(&prepared.payload)?)
            }))
        },
    )
}

/// The SHA-256 [`ContentDigest`] of the document
/// [`try_canonicalize_prepared_view`] returns, equal to the matching entry that
/// takes no state ([`try_flat_digest_view`](super::try_flat_digest_view),
/// [`try_canonical_sha256_view`](super::try_canonical_sha256_view)). The document
/// is not built.
///
/// The stop signal is polled once at the start, once per line, once per label,
/// before each 64 KiB of the document is hashed and once at the end.
///
/// # Errors
/// Exactly [`try_canonicalize_prepared_view`]'s, except that nothing is admitted
/// to the owned account; the account must still exist, as for the matching entry.
pub fn try_digest_prepared_view<D: FallibleDatasetView + ContentIdentified>(
    view: &D,
    request: CanonRequest<'_>,
    prepared: &PreparedCanon<D::Id>,
    control: &mut CanonicalizationControl<'_>,
) -> PreparedResult<D, ContentDigest> {
    control.run(
        request.search(CanonOutput::Sha256Digest),
        storage_refusal,
        |run| {
            settle(checkpointed_drain(view, |view| {
                Ok(bound(view, request, prepared, run)?
                    .digest_prepared(&prepared.payload, Sha256::new())
                    .map(ContentDigest::from_raw)?)
            }))
        },
    )
}

/// BLAKE3-256 over the document [`try_canonicalize_prepared_view`] returns, as
/// [`try_flat_blake3_view`](super::try_flat_blake3_view) and
/// [`try_canonical_blake3_view`](super::try_canonical_blake3_view) compute it.
/// The document is not built; the stop signal is polled as by
/// [`try_digest_prepared_view`].
///
/// # Errors
/// Exactly [`try_digest_prepared_view`]'s.
pub fn try_blake3_prepared_view<D: FallibleDatasetView + ContentIdentified>(
    view: &D,
    request: CanonRequest<'_>,
    prepared: &PreparedCanon<D::Id>,
    control: &mut CanonicalizationControl<'_>,
) -> PreparedResult<D, [u8; 32]> {
    control.run(
        request.search(CanonOutput::Blake3Digest),
        storage_refusal,
        |run| {
            settle(checkpointed_drain(view, |view| {
                Ok(bound(view, request, prepared, run)?
                    .digest_prepared(&prepared.payload, purrdf_hash::blake3::Hasher::new())?)
            }))
        },
    )
}

impl<D: DatasetView> CanonState<'_, D> {
    /// Issue labels and order the lines once, and keep both in a
    /// [`PreparedCanon`] admitted to the source's owned account. Nothing is
    /// spelled for output.
    fn prepare(
        self,
        request: CanonRequest<'_>,
        snapshot: Digest32,
    ) -> Result<PreparedCanon<D::Id>, CanonError<D::ReadError>> {
        self.with_issued_labels(|canonical, issuer_memory| {
            issuer_memory.release_vec(std::mem::take(&mut canonical.canonical.order))?;
            canonical.run.phase(CanonPhase::Output);
            let mut builder = Builder::new(canonical.ds, request, snapshot)?;
            builder.labels(&canonical.canonical)?;
            let reservation = canonical
                .ds
                .reserve_workspace(0)
                .map_err(CanonError::Read)?;
            rendering::ScratchGrant::new(reservation).run(|memory| {
                let ordered = canonical.order_canonical_lines(memory)?;
                builder.lines(&ordered)?;
                Ok(ordered.release(memory)?)
            })?;
            canonical
                .run
                .check_stop()
                .map_err(|_| CanonError::Stopped)?;
            builder.finish(canonical.stop)
        })
    }

    /// The document of a prepared state, spelled from the view with its labels.
    fn document_prepared(
        self,
        prepared: &Fields<D::Id>,
    ) -> Result<Canonicalized<D::Id>, CanonError<D::ReadError>> {
        self.run.phase(CanonPhase::Output);
        let mut result = result::ResultBuilder::new(self.ds, self.presentation)?;
        let reservation = self.ds.reserve_workspace(0).map_err(CanonError::Read)?;
        rendering::ScratchGrant::new(reservation).run(|memory| {
            self.emit_prepared_lines(prepared, memory, &mut result)?;
            let labels = &prepared.labels;
            result.reserve_labels(labels.len())?;
            result.copy_label_text(&labels.text)?;
            for (id, range) in labels.iter() {
                self.run.check_stop().map_err(|_| CanonError::Stopped)?;
                result.issued_label(id, range)?;
            }
            self.run.check_stop().map_err(|_| CanonError::Stopped)?;
            result.finish(self.stop)
        })
    }

    /// The digest of a prepared state's document, hashed as its lines are
    /// spelled. The owned account is required as the matching entry requires
    /// it, and nothing is charged to it.
    fn digest_prepared<H: output::Absorb>(
        self,
        prepared: &Fields<D::Id>,
        hasher: H,
    ) -> Result<[u8; 32], CanonError<D::ReadError>> {
        self.run.phase(CanonPhase::Output);
        let _owned = SourceGrant::new(self.ds)?;
        let reservation = self.ds.reserve_workspace(0).map_err(CanonError::Read)?;
        let mut sink = output::Streamed::new(hasher, self.run)?;
        rendering::ScratchGrant::new(reservation).run(|memory| {
            self.emit_prepared_lines(prepared, memory, &mut sink)?;
            // One poll per label, as the document run makes, over nothing.
            for _ in 0..prepared.labels.len() {
                self.run.check_stop().map_err(|_| CanonError::Stopped)?;
            }
            sink.finish()
        })
    }

    /// Spell the lines a prepared state kept, in their kept order and with its
    /// labels, into `sink`.
    fn emit_prepared_lines<S: Admission + ?Sized>(
        &self,
        prepared: &Fields<D::Id>,
        memory: &mut Memory<'_, S>,
        sink: &mut dyn output::LineSink<D::ReadError>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let retained = &prepared.lines;
        let spelling = retained.spelling();
        let table = retained.table();
        let ranks = retained.ranks();
        let total = retained.total();
        let mut line = String::new();
        memory.reserve_string(&mut line, retained.longest())?;
        sink.begin(total)?;
        let mut written = 0usize;
        let mut at = 0usize;
        while at < ranks.len() {
            self.check_stop().map_err(CanonError::with_read_error)?;
            line.clear();
            at = order::spell_line(table, ranks, at, |symbol, meta| {
                self.render_prepared_symbol(
                    &spelling,
                    &prepared.labels,
                    (symbol, meta),
                    &mut line,
                    memory,
                )
            })?;
            written = written
                .checked_add(line.len())
                .filter(|&written| written <= total)
                .ok_or(CanonError::SourceInconsistent)?;
            sink.line(&line)?;
        }
        if written != total {
            return Err(CanonError::SourceInconsistent);
        }
        memory.release_string(line)?;
        Ok(())
    }

    /// Spell one kept symbol, a leaf with its trailing space, at `out`'s end. A
    /// blank node is spelled from its kept label once the view confirms it is
    /// still a blank node; every other leaf is read from the view again, as the
    /// run that kept it read it.
    ///
    /// A view that does not present the snapshot the state was built from is
    /// refused as [`CanonError::SourceInconsistent`] wherever that shows: a term
    /// of another kind than the one recorded, a blank node where another term was
    /// recorded, a triple term where a leaf was recorded, or another length.
    fn render_prepared_symbol<S: Admission + ?Sized>(
        &self,
        spelling: &order::Spelling<'_, D::Id>,
        labels: &Labels<D::Id>,
        (symbol, meta): (u32, order::Meta),
        out: &mut String,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), CanonError<D::ReadError>> {
        let kind = meta.kind();
        if kind == order::Kind::Fixed {
            return self.write_fixed(symbol, out, memory);
        }
        let before = out.len();
        if meta.arena() {
            memory.push_str(out, spelling.arena_text(symbol))?;
        } else if kind == order::Kind::Blank {
            let rep = spelling.rep(symbol);
            let Some(guard) = self.ds.resolve_if_ready(rep) else {
                return Err(self.latched_read_error());
            };
            if !matches!(guard.term(), TermRef::Blank { .. }) {
                return Err(CanonError::SourceInconsistent);
            }
            let label = labels.get(rep).ok_or(CanonError::SourceInconsistent)?;
            memory.append_text(out, |out| write_blank(label, out))?;
        } else if kind == order::Kind::Iri && meta.clean() {
            self.write_clean_iri(spelling.rep(symbol), out, memory)?;
        } else {
            // No label comes from this renderer: a recorded blank node was spelled
            // above, and one found here, where another term was recorded, is refused.
            let rep = spelling.rep(symbol);
            let unlabelled = BlankRender::FirstDegree { focus: rep };
            match self.write_leaf(rep, unlabelled, out, memory, None)? {
                Leaf::Written(LeafKind::Blank) | Leaf::Triple { .. } => {
                    return Err(CanonError::SourceInconsistent);
                }
                Leaf::Written(_) => {}
                Leaf::NotReady => return Err(self.latched_read_error()),
            }
        }
        if out.len() - before != spelling.len(symbol, meta) {
            return Err(CanonError::SourceInconsistent);
        }
        memory.push_char(out, ' ')?;
        Ok(())
    }
}
