// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Operation-scoped, fallible reads over a sealed [`PagedDataset`].
//!
//! [`PagedQueryView`] keeps its own page cache, exact resource accounting, and sticky
//! terminal error. Its [`DatasetView`] iterators stop at the first operational fault;
//! a query engine then samples [`FallibleDatasetView::operation_status`] before it can
//! publish any internally-computed rows as a complete result.

use crate::dataset_view::lock_read_state;
use purrdf_lex::allocation::{
    NativeCause, Shared, SharedAllocError, StorageError, retain_native_cause,
};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};

use crate::RdfStoreCapabilities;
use crate::dataset_view::{DatasetView, FallibleDatasetView, GraphMatch, ViewOperationStatus};
use crate::governor::{ResourceDimension, ResourceVector, StopCause};
use crate::ir::{GlobalTermId, QuadIds, RdfDataset, TermValue};

use super::admission::{self, PageAdmission};
use super::summary::{PageStream, PageSummary};
use super::{
    PageDataError, PageFault, PageFaultKind, PageGeneration, PageId, PageMaterialization,
    PagedDataset, summary_drift,
};

/// Exact resource ceilings for one [`PagedQueryView`].
///
/// Limits are inclusive: a page is admitted when its addition leaves consumption
/// equal to the corresponding ceiling, and refused only when it would exceed it.
/// Cached re-reads of an already-admitted page consume neither another page nor more
/// bytes. Zero is a valid hard limit.
///
/// This type is the **I/O projection of [`ResourceVector`]**, not a second budget
/// system. The paged tier bounds I/O — [`ResourceDimension::Pages`] and
/// [`ResourceDimension::Bytes`] — while the evaluation tier bounds compute (fuel,
/// answer rows, intermediate cells, scratch bytes, remote requests, UDF depth). Both
/// name the one governance vocabulary, so a caller holding a whole-execution
/// [`ResourceVector`] reads its I/O ceilings out with
/// [`from_resource_vector`](PagedQueryLimits::from_resource_vector) and a caller
/// holding paged limits lifts them in with
/// [`to_resource_vector`](PagedQueryLimits::to_resource_vector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagedQueryLimits {
    /// Maximum number of distinct pages the operation may admit.
    pub max_pages: u64,
    /// Maximum sum of provider-reported page byte charges the operation may admit.
    pub max_bytes: u64,
}

impl PagedQueryLimits {
    /// Construct explicit inclusive page and byte ceilings.
    #[must_use]
    pub const fn new(max_pages: u64, max_bytes: u64) -> Self {
        Self {
            max_pages,
            max_bytes,
        }
    }

    /// No practical resource ceiling. Provider failures, cancellation, deadlines,
    /// generation drift, and invalid data remain fully checked.
    pub const UNBOUNDED: Self = Self::new(u64::MAX, u64::MAX);

    /// Lift these I/O ceilings into the shared governance vector.
    ///
    /// Only [`ResourceDimension::Pages`] and [`ResourceDimension::Bytes`] are set;
    /// every compute dimension is left at `u64::MAX`. Projecting an I/O limit
    /// therefore can never accidentally impose a compute ceiling.
    #[must_use]
    pub const fn to_resource_vector(self) -> ResourceVector {
        ResourceVector::UNBOUNDED
            .with(ResourceDimension::Pages, self.max_pages)
            .with(ResourceDimension::Bytes, self.max_bytes)
    }

    /// Read the I/O ceilings back out of the shared governance vector.
    ///
    /// Compute dimensions are ignored: they are the evaluation tier's half of the same
    /// vector and have no meaning to a paged view.
    #[must_use]
    pub const fn from_resource_vector(vector: ResourceVector) -> Self {
        Self::new(
            vector.get(ResourceDimension::Pages),
            vector.get(ResourceDimension::Bytes),
        )
    }
}

/// Deterministic evidence accumulated by one paged query operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagedQueryEvidence {
    /// The immutable snapshot generation requested by the operation.
    pub generation: PageGeneration,
    /// Every first page request in evaluation order, including the request that
    /// encountered a fault or exceeded a budget.
    pub requested_pages: Vec<PageId>,
    /// Number of distinct pages successfully validated and admitted.
    pub consumed_pages: u64,
    /// Sum of the provider-reported byte charges of admitted pages.
    pub consumed_bytes: u64,
}

impl thin_rust_error::StructuredError for PagedQueryEvidence {
    fn visit<'error>(&'error self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>) {
        use thin_rust_error::ErrorValue;
        let Self {
            generation,
            requested_pages,
            consumed_pages,
            consumed_bytes,
        } = self;
        visitor.variant("paged-query-evidence");
        visitor.value(
            Some("generation"),
            ErrorValue::Unsigned(generation.0.into()),
        );
        visitor.value(
            Some("consumed_pages"),
            ErrorValue::Unsigned((*consumed_pages).into()),
        );
        visitor.value(
            Some("consumed_bytes"),
            ErrorValue::ByteCount((*consumed_bytes).into()),
        );
        visitor.begin_list(Some("requested_pages"), requested_pages.len());
        for page in requested_pages {
            visitor.value(None, ErrorValue::Unsigned(page.0.into()));
        }
        visitor.end_list();
    }
}

impl PagedQueryEvidence {
    fn new(generation: PageGeneration) -> Self {
        Self {
            generation,
            requested_pages: Vec::new(),
            consumed_pages: 0,
            consumed_bytes: 0,
        }
    }
}

/// The typed terminal error of a [`PagedQueryView`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PagedQueryError {
    /// Physical storage refusal while comparing certified value endpoints.
    RangeStorage(StorageError),
    /// The provider changed its dense page layout at a checkpoint.
    PageCountMismatch {
        /// Pinned page count.
        expected: u64,
        /// Observed page count.
        actual: u64,
    },
    /// A particular source of a physical composition failed its checkpoint.
    SourceSnapshot {
        /// Chronological source ordinal, independent of its page ordinals.
        source: u64,
        /// The original typed checkpoint failure.
        error: Shared<Self>,
    },
    /// Retaining a source checkpoint failure exhausted storage.
    SourceStorage {
        /// Chronological source ordinal.
        source: u64,
        /// The refusal to retain the original cause.
        cause: SharedAllocError,
    },
    /// A physical stack page failed with the original source fault.
    SourcePage(PageFault),
    /// The provider failed for an implementation-specific operational reason.
    Provider {
        /// The requested page.
        page: PageId,
        /// Provider diagnostic detail.
        message: String,
    },
    /// A provider could not read the page and returned its original cause.
    ProviderRead {
        /// The requested page.
        page: PageId,
        /// The original provider failure.
        cause: PageReadCause,
    },
    /// A page or the provider belongs to a different immutable snapshot.
    StaleGeneration {
        /// The requested page at which drift was observed, or `None` when a status
        /// checkpoint detected provider-wide drift before any page request.
        page: Option<PageId>,
        /// The operation's sealed generation.
        expected: PageGeneration,
        /// The provider/materialization generation observed.
        actual: PageGeneration,
    },
    /// Admitting another distinct page would exceed the page ceiling.
    PageBudgetExceeded {
        /// The page whose admission was refused.
        page: PageId,
        /// Inclusive page ceiling.
        limit: u64,
        /// Successfully admitted pages before the refused request.
        consumed: u64,
    },
    /// Admitting a page's charged bytes would exceed the byte ceiling.
    ByteBudgetExceeded {
        /// The page whose admission was refused.
        page: PageId,
        /// Inclusive byte ceiling.
        limit: u64,
        /// Successfully charged bytes before the refused request.
        consumed: u64,
        /// The sealed byte charge of the refused page.
        page_bytes: u64,
    },
    /// A host-supplied stop signal fired: the host or caller cancelled the
    /// operation, or a host-owned deadline expired.
    ///
    /// The deadline is always the **host's** measurement, never this crate's: nothing on
    /// the paging path reads a clock, so which pages an operation admitted stays a
    /// function of the provider states it saw and of nothing else. The evaluation tier
    /// does ship a clock reader — `purrdf_sparql_eval::governor::WallDeadline`, so that a
    /// caller need not hand-roll a stop signal to get a deadline — and it reports its trip
    /// through this same [`StopCause`] vocabulary. It cannot reach this variant, which is
    /// raised only by a provider.
    Stopped {
        /// The requested page.
        page: PageId,
        /// Which stop signal the host reported.
        cause: StopCause,
        /// Provider diagnostic detail.
        message: String,
    },
    /// A page request exceeded the provider's table.
    OutOfRange(PageFault),
    /// A materialized page could not be summarized.
    Summary {
        /// The requested page.
        page: PageId,
        /// Original summary refusal.
        cause: super::PageSummaryError,
    },
    /// Materialized data or metadata violated the sealed page contract.
    InvalidData {
        /// The requested page.
        page: PageId,
        /// Native comparison or original provider diagnostic.
        cause: PageDataError,
    },
}

/// A shareable cause of an operation-scoped page read failure.
///
/// Shared failures compare by owner identity. Inline storage refusals compare by value.
#[derive(Debug, Clone)]
pub struct PageReadCause(PageReadError);

#[derive(Debug, Clone)]
enum PageReadError {
    Opaque(Shared<Box<dyn std::error::Error + Send + Sync>>),
    Native(NativeCause),
    Shared(SharedAllocError),
    Storage(StorageError),
}

impl PageReadCause {
    pub(super) fn boxed(cause: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self(match Shared::try_new(cause) {
            Ok(error) => PageReadError::Opaque(error),
            Err(error) => PageReadError::Shared(error),
        })
    }

    pub(super) fn native(cause: impl thin_rust_error::NativeError + 'static) -> Self {
        Self(match retain_native_cause(cause) {
            Ok(error) => PageReadError::Native(error),
            Err(error) => PageReadError::Storage(error),
        })
    }

    pub(super) const fn storage_refused(&self) -> bool {
        matches!(self.0, PageReadError::Storage(_) | PageReadError::Shared(_))
    }

    pub(super) fn error(&self) -> &(dyn std::error::Error + 'static) {
        match &self.0 {
            PageReadError::Opaque(cause) => &***cause,
            PageReadError::Native(cause) => &***cause,
            PageReadError::Shared(cause) => cause,
            PageReadError::Storage(cause) => cause,
        }
    }

    pub(super) fn structured(&self) -> Option<&dyn thin_rust_error::StructuredError> {
        match &self.0 {
            PageReadError::Opaque(cause) => cause
                .downcast_ref::<std::io::Error>()
                .map(|error| error as &dyn thin_rust_error::StructuredError),
            PageReadError::Native(cause) => Some(&***cause),
            PageReadError::Shared(cause) => Some(cause),
            PageReadError::Storage(cause) => Some(cause),
        }
    }
}

impl PartialEq for PageReadCause {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (PageReadError::Opaque(left), PageReadError::Opaque(right)) => {
                Shared::ptr_eq(left, right)
            }
            (PageReadError::Native(left), PageReadError::Native(right)) => {
                core::ptr::eq(left.as_ref(), right.as_ref())
            }
            (PageReadError::Shared(left), PageReadError::Shared(right)) => left == right,
            (PageReadError::Storage(left), PageReadError::Storage(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for PageReadCause {}

impl PagedQueryError {
    pub(super) fn source_snapshot(source: usize, error: Self) -> Self {
        let source = source as u64;
        match Shared::try_new(error) {
            Ok(error) => Self::SourceSnapshot { source, error },
            Err(cause) => Self::SourceStorage { source, cause },
        }
    }
}

impl thin_rust_error::StructuredError for PagedQueryError {
    thin_rust_error::error_visit! {
        RangeStorage(cause) => "paged-query-range-storage" { "cause" => Cause(cause) },
        OutOfRange(cause) => "paged-query-out-of-range" { "cause" => Cause(cause) },
        PageCountMismatch { expected, actual } => "paged-query-page-count-mismatch" {
            "expected" => Unsigned(u128::from(*expected)), "actual" => Unsigned(u128::from(*actual)),
        },
        SourcePage(cause)=>"paged-query-source-page" { "cause"=>Cause(cause) },
        SourceStorage{source,cause}=>"paged-query-source-storage" {
            "source"=>Unsigned(u128::from(*source)),"cause"=>Cause(cause),
        },
        SourceSnapshot { source, error } => "paged-query-source-snapshot" {
            "source" => Unsigned(u128::from(*source)), "cause" => Cause(&**error),
        },
        Provider { page, message } => "paged-query-provider" {
            "page" => Unsigned(u128::from(page.0)), "message" => Message(message),
        },
        ProviderRead { page, cause } => "paged-query-provider-read" {
            "page" => Unsigned(u128::from(page.0)),
            "cause" => Value(cause.structured().map_or(
                thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Cause)),
        },
        StaleGeneration { page, expected, actual } => "paged-query-stale-generation" {
            "page" => Value(page.map_or(thin_rust_error::ErrorValue::Absent,
                |page| thin_rust_error::ErrorValue::Unsigned(u128::from(page.0)))),
            "expected" => Unsigned(u128::from(expected.0)), "actual" => Unsigned(u128::from(actual.0)),
        },
        PageBudgetExceeded { page, limit, consumed } => "paged-query-page-budget-exceeded" {
            "page" => Unsigned(u128::from(page.0)), "limit" => Unsigned(u128::from(*limit)),
            "consumed" => Unsigned(u128::from(*consumed)),
        },
        ByteBudgetExceeded { page, limit, consumed, page_bytes } => "paged-query-byte-budget-exceeded" {
            "page" => Unsigned(u128::from(page.0)), "limit" => ByteCount(u128::from(*limit)),
            "consumed" => ByteCount(u128::from(*consumed)), "page_bytes" => ByteCount(u128::from(*page_bytes)),
        },
        Stopped { page, cause, message } => "paged-query-stopped" {
            "page" => Unsigned(u128::from(page.0)), "cause" => Record(cause), "message" => Message(message),
        },
        Summary{page,cause}=>"paged-query-summary"{
            "page"=>Unsigned(u128::from(page.0)),"cause"=>Cause(cause),
        },
        InvalidData { page, cause } => "paged-query-invalid-data" {
            "page" => Unsigned(u128::from(page.0)), "cause" => Cause(cause),
        },
    }
}

impl From<PageFault> for PagedQueryError {
    fn from(fault: PageFault) -> Self {
        match fault.kind {
            PageFaultKind::SourcePage { .. } => Self::SourcePage(fault),
            PageFaultKind::OutOfRange { .. } => Self::OutOfRange(fault),
            PageFaultKind::ProviderRead(cause) => Self::ProviderRead {
                page: fault.page,
                cause,
            },
            PageFaultKind::InvalidNative(cause) => Self::InvalidData {
                page: fault.page,
                cause: PageDataError::Native(cause),
            },
            PageFaultKind::Provider => Self::Provider {
                page: fault.page,
                message: fault.message.into_string(),
            },
            PageFaultKind::StaleGeneration { expected, actual } => Self::StaleGeneration {
                page: Some(fault.page),
                expected,
                actual,
            },
            PageFaultKind::Stopped(cause) => Self::Stopped {
                page: fault.page,
                cause,
                message: fault.message.into_string(),
            },

            PageFaultKind::Summary(cause) => Self::Summary {
                page: fault.page,
                cause,
            },
            PageFaultKind::Drift(cause) => Self::InvalidData {
                page: fault.page,
                cause: PageDataError::Drift(cause),
            },
            PageFaultKind::InvalidData => Self::InvalidData {
                page: fault.page,
                cause: PageDataError::Provider(fault.message.into_string()),
            },
        }
    }
}

impl std::fmt::Display for PagedQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RangeStorage(error) => error.fmt(f),
            Self::SourcePage(error) | Self::OutOfRange(error) => error.fmt(f),
            Self::SourceStorage { source, cause } => {
                write!(f, "retaining source {source} checkpoint: {cause}")
            }
            Self::PageCountMismatch { expected, actual } => write!(
                f,
                "provider page count changed: expected {expected}, got {actual}"
            ),
            Self::SourceSnapshot { source, error } => {
                write!(f, "source {source}: {}", error.as_ref())
            }
            Self::Provider { page, message } => {
                write!(
                    f,
                    "provider failure materializing page {}: {message}",
                    page.0
                )
            }
            Self::ProviderRead { page, cause } => write!(
                f,
                "provider failure materializing page {}: {}",
                page.0,
                cause.error()
            ),
            Self::StaleGeneration {
                page,
                expected,
                actual,
            } => match page {
                Some(page) => write!(
                    f,
                    "stale generation materializing page {}: expected {expected}, got {actual}",
                    page.0
                ),
                None => write!(
                    f,
                    "stale provider generation at operation checkpoint: expected {expected}, \
                     got {actual}"
                ),
            },
            Self::PageBudgetExceeded {
                page,
                limit,
                consumed,
            } => write!(
                f,
                "page budget exceeded requesting page {}: consumed {consumed}, limit {limit}",
                page.0
            ),
            Self::ByteBudgetExceeded {
                page,
                limit,
                consumed,
                page_bytes,
            } => write!(
                f,
                "byte budget exceeded requesting page {}: consumed {consumed}, page charge \
                 {page_bytes}, limit {limit}",
                page.0
            ),
            Self::Stopped {
                page,
                cause,
                message,
            } => {
                write!(
                    f,
                    "{} materializing page {}: {message}",
                    cause.label(),
                    page.0
                )
            }
            Self::Summary {
                page,
                cause:
                    cause @ (super::PageSummaryError::Storage(_)
                    | super::PageSummaryError::IdentityStorage(_)),
            } => write!(f, "storage refusal materializing page {}: {cause}", page.0),
            Self::Summary { page, cause } => {
                write!(f, "invalid data materializing page {}: {cause}", page.0)
            }
            Self::InvalidData { page, cause } => {
                write!(f, "invalid data materializing page {}: {cause}", page.0)
            }
        }
    }
}

impl std::error::Error for PagedQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RangeStorage(error) => Some(error),
            Self::SourcePage(error) | Self::OutOfRange(error) => Some(error),
            Self::SourceStorage { cause, .. } => Some(cause),
            Self::Summary { cause, .. } => Some(cause),
            Self::InvalidData {
                cause: PageDataError::Native(cause),
                ..
            } => Some(cause.error()),
            Self::InvalidData { cause, .. } => Some(cause),
            Self::SourceSnapshot { error, .. } => Some(error.as_ref()),
            Self::ProviderRead { cause, .. } => Some(cause.error()),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct QueryPageCache {
    materialization: OnceLock<Result<Arc<RdfDataset>, PagedQueryError>>,
}

impl QueryPageCache {
    fn new() -> Self {
        Self {
            materialization: OnceLock::new(),
        }
    }
}

#[derive(Debug)]
struct QueryState {
    evidence: PagedQueryEvidence,
    error: Option<PagedQueryError>,
}

/// An operation-local, fallible [`DatasetView`] over a sealed [`PagedDataset`].
///
/// Construct a fresh view for each execution. Successfully admitted pages are cached
/// only for that operation. The first failure is sticky: no later iterator yields a
/// row, and [`FallibleDatasetView::operation_status`] continues to report the same
/// root cause and evidence.
pub struct PagedQueryView<'dataset> {
    dataset: &'dataset PagedDataset,
    limits: PagedQueryLimits,
    pages: Box<[QueryPageCache]>,
    state: Mutex<QueryState>,
}

impl std::fmt::Debug for PagedQueryView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("PagedQueryView");
        debug
            .field("dataset", &self.dataset)
            .field("limits", &self.limits);
        match self.state.try_lock() {
            Ok(state) => {
                debug
                    .field("evidence", &state.evidence)
                    .field("error", &state.error);
            }
            Err(TryLockError::WouldBlock) => {
                debug.field("state", &"<locked>");
            }
            Err(TryLockError::Poisoned(error)) => {
                let state = error.into_inner();
                debug
                    .field("evidence", &state.evidence)
                    .field("error", &state.error)
                    .field("state_poisoned", &true);
            }
        }
        debug.finish_non_exhaustive()
    }
}

impl PagedDataset {
    /// Start a fresh operation-scoped fallible view with explicit resource limits.
    ///
    /// Use the returned view only through an execution boundary that checks
    /// [`FallibleDatasetView::operation_status`] before and after evaluation. Passing
    /// it to an ordinary `DatasetView`-only query entry point would discard its
    /// completeness signal. Construct a new view for every operation; caches,
    /// evidence, limits, and the first sticky error are operation-local.
    #[must_use]
    pub fn query_view(&self, limits: PagedQueryLimits) -> PagedQueryView<'_> {
        PagedQueryView::new(self, limits)
    }
}

impl<'dataset> PagedQueryView<'dataset> {
    /// Physical stream candidates share the ordinary admission/cache/budget home.
    /// Side-table summaries support exact subject and graph tests; predicate/object
    /// presence is conservative until the admitted row is filtered.
    pub(super) fn stream_pattern(
        &self,
        stream: PageStream,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = (PageId, QuadIds<GlobalTermId>)> + '_ {
        self.stream_pattern_range(stream, s, p, o, g, 0..self.dataset.pages.len())
    }

    pub(super) fn stream_pattern_range(
        &self,
        stream: PageStream,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
        range: std::ops::Range<usize>,
    ) -> impl Iterator<Item = (PageId, QuadIds<GlobalTermId>)> + '_ {
        self.stream_pattern_value_range(
            stream,
            (s, p, o, g),
            range,
            None::<crate::AnnotationValueRange<'_>>,
        )
    }

    pub(super) fn stream_pattern_value_range<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        stream: PageStream,
        (s, p, o, g): (
            Option<GlobalTermId>,
            Option<GlobalTermId>,
            Option<GlobalTermId>,
            GraphMatch<GlobalTermId>,
        ),
        range: std::ops::Range<usize>,
        values: Option<R>,
    ) -> impl Iterator<Item = (PageId, QuadIds<GlobalTermId>)> + 'a {
        let stopping = values.clone();
        admission::candidate_pages_for_stream_in_range(
            self.dataset.graph_index(),
            self.dataset.page_count(),
            g,
            stream,
            range.start as u64..range.end as u64,
        )
        .map(move |id| &self.dataset.pages[id.0 as usize])
        .take_while(move |_| {
            !self.failed()
                && stopping.as_ref().is_none_or(|range| {
                    range
                        .value_range()
                        .workspace
                        .is_none_or(|workspace| !workspace.stopped())
                })
        })
        .filter(move |slot| stream_admitted(slot, stream, s, p, o, g))
        .filter(move |slot| {
            if self.failed() {
                return false;
            }
            values.as_ref().is_none_or(|values| {
                match self
                    .dataset
                    .range_may_match(slot, stream, p, values.value_range())
                {
                    Ok(matches) => matches,
                    Err(error) => {
                        lock_read_state(&self.state)
                            .error
                            .get_or_insert(PagedQueryError::RangeStorage(error));
                        false
                    }
                }
            })
        })
        .flat_map(move |slot| {
            self.page(slot.id).into_iter().flat_map(move |page| {
                let local = if stream == PageStream::Base {
                    match admission::admit_pattern(&slot.translation, s, p, o, g) {
                        PageAdmission::Admit(local) => Some(local),
                        PageAdmission::Skip(_) => None,
                    }
                } else {
                    None
                };
                let local_s = s.and_then(|s| slot.translation.to_local(s));
                let rows = local
                    .into_iter()
                    .flat_map(move |local| {
                        page.quads_for_pattern_indexed(local.s, local.p, local.o, local.g)
                    })
                    .chain(
                        (stream == PageStream::Reifier && local_s.is_none())
                            .then_some(())
                            .into_iter()
                            .flat_map(move |()| page.reifier_quads()),
                    )
                    .chain(
                        local_s
                            .filter(|_| stream == PageStream::Reifier)
                            .into_iter()
                            .flat_map(move |s| page.reifier_quads_of(s)),
                    )
                    .chain(
                        (stream == PageStream::Annotation && local_s.is_none())
                            .then_some(())
                            .into_iter()
                            .flat_map(move |()| page.annotation_quads()),
                    )
                    .chain(
                        local_s
                            .filter(|_| stream == PageStream::Annotation)
                            .into_iter()
                            .flat_map(move |s| {
                                page.annotations_of_with_graph(s)
                                    .map(move |(p, o, g)| QuadIds { s, p, o, g })
                            }),
                    );
                rows.map(move |row| (slot.id, row.map_ids(|id| slot.translation.to_global(id))))
                    .filter(move |(_, row)| {
                        s.is_none_or(|s| s == row.s)
                            && p.is_none_or(|p| p == row.p)
                            && o.is_none_or(|o| o == row.o)
                            && g.matches(row.g)
                    })
            })
        })
    }

    pub(super) fn stream_estimate(
        &self,
        stream: PageStream,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> u64 {
        admission::candidate_pages_for_stream(
            self.dataset.graph_index(),
            self.dataset.page_count(),
            g,
            stream,
        )
        .map(|id| &self.dataset.pages[id.0 as usize])
        .filter(|slot| stream_admitted(slot, stream, s, p, o, g))
        .map(|slot| {
            let summary = slot.translation.summary();
            if stream == PageStream::Base {
                return match admission::admit_pattern(&slot.translation, s, p, o, g) {
                    PageAdmission::Admit(local) => {
                        admission::estimate_admitted_page(summary, local, slot.quad_count)
                    }
                    PageAdmission::Skip(_) => 0,
                };
            }
            match g {
                GraphMatch::Default => summary.default_rows(stream),
                GraphMatch::Named(g) => summary.graph_rows(
                    slot.translation.to_local(g).expect("admitted graph"),
                    stream,
                ),
                GraphMatch::Any => summary.default_rows(stream).saturating_add(
                    summary
                        .declared_graphs()
                        .map(|g| summary.graph_rows(g, stream))
                        .fold(0, u64::saturating_add),
                ),
            }
        })
        .fold(0, u64::saturating_add)
    }
    /// Start a fresh operation over `dataset` with explicit resource limits.
    #[must_use]
    pub fn new(dataset: &'dataset PagedDataset, limits: PagedQueryLimits) -> Self {
        let pages = (0..dataset.pages.len())
            .map(|_| QueryPageCache::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            dataset,
            limits,
            pages,
            state: Mutex::new(QueryState {
                evidence: PagedQueryEvidence::new(dataset.generation),
                error: None,
            }),
        }
    }

    /// The immutable resource ceilings for this operation.
    #[must_use]
    pub const fn limits(&self) -> PagedQueryLimits {
        self.limits
    }

    pub(super) fn failed(&self) -> bool {
        lock_read_state(&self.state).error.is_some()
    }

    fn page(&self, id: PageId) -> Option<&Arc<RdfDataset>> {
        // Once any page fails, no cached page may leak further rows from internal
        // partial evaluation.
        if self.failed() {
            return None;
        }
        let index = usize::try_from(id.0).expect("page id fits usize");
        let cache = self.pages.get(index)?;
        cache
            .materialization
            .get_or_init(|| self.materialize_page(id))
            .as_ref()
            .ok()
    }

    fn materialize_page(&self, id: PageId) -> Result<Arc<RdfDataset>, PagedQueryError> {
        let index = usize::try_from(id.0).expect("page id fits usize");
        let slot = &self.dataset.pages[index];
        // Hold the operation lock across this first materialization. The public query
        // boundary forces sequential evaluation; the lock additionally makes a
        // misused concurrent view admit each page and update evidence atomically.
        let mut state = lock_read_state(&self.state);
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        state.evidence.requested_pages.push(id);

        if let Err(error) = self
            .dataset
            .provider
            .check_snapshot(self.dataset.generation, self.dataset.page_count())
        {
            return fail(&mut state, request_error(error, id));
        }
        if state.evidence.consumed_pages >= self.limits.max_pages {
            let consumed = state.evidence.consumed_pages;
            return fail(
                &mut state,
                PagedQueryError::PageBudgetExceeded {
                    page: id,
                    limit: self.limits.max_pages,
                    consumed,
                },
            );
        }
        let Some(next_bytes) = state.evidence.consumed_bytes.checked_add(slot.byte_len) else {
            let consumed = state.evidence.consumed_bytes;
            return fail(
                &mut state,
                PagedQueryError::ByteBudgetExceeded {
                    page: id,
                    limit: self.limits.max_bytes,
                    consumed,
                    page_bytes: slot.byte_len,
                },
            );
        };
        if next_bytes > self.limits.max_bytes {
            let consumed = state.evidence.consumed_bytes;
            return fail(
                &mut state,
                PagedQueryError::ByteBudgetExceeded {
                    page: id,
                    limit: self.limits.max_bytes,
                    consumed,
                    page_bytes: slot.byte_len,
                },
            );
        }

        let materialization = match self.dataset.provider.materialize(id) {
            Ok(materialization) => materialization,
            Err(error) => return fail(&mut state, error.into()),
        };
        if let Err(error) = self.validate_materialization(id, &materialization) {
            return fail(&mut state, error);
        }
        if let Err(error) = self
            .dataset
            .provider
            .check_snapshot(self.dataset.generation, self.dataset.page_count())
        {
            return fail(&mut state, request_error(error, id));
        }

        state.evidence.consumed_pages += 1;
        state.evidence.consumed_bytes = next_bytes;
        drop(state);
        Ok(materialization.dataset)
    }

    fn validate_materialization(
        &self,
        id: PageId,
        materialization: &PageMaterialization,
    ) -> Result<(), PagedQueryError> {
        let index = usize::try_from(id.0).expect("page id fits usize");
        let slot = &self.dataset.pages[index];
        if materialization.generation != self.dataset.generation {
            return Err(PagedQueryError::StaleGeneration {
                page: Some(id),
                expected: self.dataset.generation,
                actual: materialization.generation,
            });
        }
        if let Some(cause) = slot.metadata_mismatch(materialization, &self.dataset.dictionary) {
            return Err(PagedQueryError::InvalidData {
                page: id,
                cause: PageDataError::Drift(cause),
            });
        }
        // UNCONDITIONAL certification, in every build profile: recompute the page's
        // O(1) summary digest from the freshly materialized content and compare it to
        // the digest sealed for this slot. The checks above compare totals and term
        // VALUES, which leaves the per-term and per-graph row SPLIT unexamined — and
        // that split is what the pruning law reads when it authorizes skipping a page
        // without materializing it. A page now carrying more rows for a term or a
        // graph than its summary claims therefore digests differently and is refused
        // here. That reaches every page this operation READS; it cannot reach a page
        // the pruning law skipped, which is never materialized and so is observed by
        // nothing on this path — an under-reporting summary there still yields a short
        // answer under a Ready status, and only the cold `verify_parts` pass can find
        // it (clause G10). Typed, and latched sticky by the caller, exactly like every
        // other refusal above: the content is provider-supplied and must never abort
        // the process.
        let digest = PageSummary::digest_of(&materialization.dataset)
            .map_err(|cause| PagedQueryError::Summary { page: id, cause })?;
        let sealed = slot.translation.summary();
        if digest != sealed.digest() {
            return Err(PagedQueryError::InvalidData {
                page: id,
                cause: PageDataError::Drift(summary_drift(
                    sealed,
                    digest,
                    &materialization.dataset,
                )),
            });
        }
        // Preserve the specific summary-drift diagnostic before checking the
        // encompassing identity, which also catches changes with equal counts.
        // The identity is recomputed from the returned rows and is BLAKE3 over
        // their sorted digests, so a provider choosing rows cannot match it with
        // other rows: this check certifies the page against a hostile provider.
        sealed
            .verify_identity(&materialization.dataset)
            .map_err(|cause| PagedQueryError::Summary { page: id, cause })?;
        Ok(())
    }
}

fn stream_admitted(
    slot: &super::PageSlot,
    stream: PageStream,
    s: Option<GlobalTermId>,
    p: Option<GlobalTermId>,
    o: Option<GlobalTermId>,
    g: GraphMatch<GlobalTermId>,
) -> bool {
    #[cfg(test)]
    tests::record_admission(stream);
    if stream == PageStream::Base {
        return matches!(
            admission::admit_pattern(&slot.translation, s, p, o, g),
            PageAdmission::Admit(_)
        );
    }
    let summary = slot.translation.summary();
    if s.is_some_and(|s| {
        slot.translation.to_local(s).is_none_or(|s| match stream {
            PageStream::Reifier => summary.reifier_rows(s) == 0,
            PageStream::Annotation => summary.annotation_rows(s) == 0,
            PageStream::Base => unreachable!(),
        })
    }) || p.is_some_and(|p| slot.translation.to_local(p).is_none())
        || o.is_some_and(|o| slot.translation.to_local(o).is_none())
    {
        return false;
    }
    match g {
        GraphMatch::Default => summary.default_rows(stream) > 0,
        GraphMatch::Named(g) => slot
            .translation
            .to_local(g)
            .is_some_and(|g| summary.graph_rows(g, stream) > 0),
        GraphMatch::Any => {
            summary.default_rows(stream) > 0
                || summary
                    .declared_graphs()
                    .any(|g| summary.graph_rows(g, stream) > 0)
        }
    }
}

fn fail<T>(state: &mut QueryState, error: PagedQueryError) -> Result<T, PagedQueryError> {
    state.error = Some(error.clone());
    Err(error)
}

fn request_error(error: PagedQueryError, id: PageId) -> PagedQueryError {
    match error {
        PagedQueryError::StaleGeneration {
            expected, actual, ..
        } => PagedQueryError::StaleGeneration {
            page: Some(id),
            expected,
            actual,
        },
        other => other,
    }
}

impl FallibleDatasetView for PagedQueryView<'_> {
    type Error = PagedQueryError;
    type Evidence = PagedQueryEvidence;

    fn operation_status(&self) -> ViewOperationStatus<Self::Error, Self::Evidence> {
        let mut state = lock_read_state(&self.state);
        // A query may require no page at all (for example, a constants-only algebra
        // expression). Check the provider generation at both engine checkpoints so
        // such an operation cannot certify a stale snapshot merely because no lazy
        // materialization occurred.
        if state.error.is_none() {
            state.error = self
                .dataset
                .provider
                .check_snapshot(self.dataset.generation, self.dataset.page_count())
                .err();
        }
        match &state.error {
            None => ViewOperationStatus::Ready {
                evidence: state.evidence.clone(),
            },
            Some(error) => ViewOperationStatus::Failed {
                error: error.clone(),
                evidence: state.evidence.clone(),
            },
        }
    }
}

impl PagedQueryView<'_> {
    pub(crate) fn annotation_quads_for_range_owned<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
        range: R,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + Send + 'a {
        self.stream_pattern_value_range(
            PageStream::Annotation,
            (None, predicate, object, graph),
            0..self.dataset.pages.len(),
            Some(range),
        )
        .map(|(_, row)| row)
    }
}

/// The paged dataset's sealed identity; a view whose reads already failed refuses.
impl crate::ContentIdentified for PagedQueryView<'_> {
    type IdentityError = PagedQueryError;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, Self::IdentityError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(self.dataset.statistics.snapshot_identity)
    }
}

impl DatasetView for PagedQueryView<'_> {
    type Id = GlobalTermId;
    type ReadError = PagedQueryError;

    fn with_cursor_reads<U: crate::CursorReads<Self>>(user: U) -> Option<U::Output> {
        Some(user.with_cursor())
    }

    fn visit_read_error<'error>(
        error: &'error Self::ReadError,
        visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>,
    ) {
        thin_rust_error::StructuredError::visit(error, visitor);
    }
    type TermGuard<'a>
        = crate::TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = ();

    fn read_error(&self) -> Option<Self::ReadError> {
        let mut state = lock_read_state(&self.state);
        if state.error.is_none() {
            state.error = self
                .dataset
                .provider
                .check_snapshot(self.dataset.generation, self.dataset.page_count())
                .err();
        }
        state.error.clone()
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.dataset.pages.iter().flat_map(move |slot| {
            self.page(slot.id).into_iter().flat_map(move |page| {
                page.quads()
                    .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
            })
        })
    }

    fn resolve(&self, id: GlobalTermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(self.dataset.dictionary.resolve(id))
    }

    /// A lookup is answered by an index or prunes storage units.
    fn lookup_reads_every_quad(&self) -> bool {
        false
    }

    fn quads_for_pattern(
        &self,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Narrow the candidate page set from the graph axis first (zero allocation),
        // then apply the full per-axis admission law before `self.page` — the only
        // materialization, and the only thing that can charge this operation's page/byte
        // budget or advance its evidence — runs for a candidate.
        let page_count =
            u64::try_from(self.dataset.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages(self.dataset.graph_index(), page_count, g).flat_map(
            move |page_id| {
                let index = usize::try_from(page_id.0).expect("page id fits usize");
                let slot = &self.dataset.pages[index];
                let admitted = match admission::admit_pattern(&slot.translation, s, p, o, g) {
                    PageAdmission::Skip(_) => None,
                    PageAdmission::Admit(local) => Some(local),
                };
                admitted.into_iter().flat_map(move |local| {
                    self.page(slot.id).into_iter().flat_map(move |page| {
                        page.quads_for_pattern_indexed(local.s, local.p, local.o, local.g)
                            .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
                    })
                })
            },
        )
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(self.dataset.dictionary.term_id_by_value(value))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        self.dataset.caps
    }

    fn len_hint(&self) -> Option<u64> {
        Some(self.dataset.total_quads)
    }

    fn probe_plan(
        &self,
        _s_bound: bool,
        _p_bound: bool,
        _o_bound: bool,
        _g: GraphMatch<GlobalTermId>,
    ) {
    }

    fn quads_for_pattern_with_plan(
        &self,
        _plan: &(),
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.quads_for_pattern(s, p, o, g)
    }

    fn cardinality_estimate(
        &self,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> u64 {
        {
            // Candidate narrowing mirrors `quads_for_pattern`. The estimate is read
            // ENTIRELY from sealed `PageSummary` metadata via
            // `admission::estimate_admitted_page` — deliberately NOT from this
            // operation's page cache (`self.pages[index].materialization`), so the
            // result never depends on whether this operation has already admitted the
            // page. A residency-dependent estimate would let plan choice — and hence
            // the `requested_pages` sequence a G-clause treats as evidence of what a
            // query actually touched — depend on incidental cache warmth rather than on
            // the snapshot and the pattern alone, so two runs of the identical query
            // against the identical snapshot could pick different plans (and the SAME
            // operation could see its own plan choice shift mid-evaluation as pages
            // warm up). Planning therefore still never materializes a page or spends
            // this operation's page/byte budget: the sealed `quad_count` fallback (no
            // axis bound) and the per-axis `PageSummary` counts (one or more axes
            // bound) are both seal-time metadata, never a fresh materialization. For a
            // pattern with exactly one bound axis the per-page contribution is EXACT.
            let page_count =
                u64::try_from(self.dataset.pages.len()).expect("resident page count fits u64");
            let mut total = 0_u64;
            for page_id in admission::candidate_pages(self.dataset.graph_index(), page_count, g) {
                let index = usize::try_from(page_id.0).expect("page id fits usize");
                let slot = &self.dataset.pages[index];
                let PageAdmission::Admit(local) =
                    admission::admit_pattern(&slot.translation, s, p, o, g)
                else {
                    continue;
                };
                let estimate = admission::estimate_admitted_page(
                    slot.translation.summary(),
                    local,
                    slot.quad_count,
                );
                total = total.saturating_add(estimate);
            }
            total
        }
    }

    fn term_count(&self) -> u64 {
        u64::try_from(self.dataset.dictionary.len()).expect("bounded local count fits u64")
    }

    fn stats_fingerprint(&self) -> u64 {
        crate::hash::stats_fingerprint(
            self.dataset.total_quads,
            u64::try_from(self.dataset.dictionary.len())
                .expect("resident dictionary count fits u64"),
        )
    }

    fn statistics(&self) -> Option<&dyn crate::SnapshotStatistics<GlobalTermId>> {
        self.read_error()
            .is_none()
            .then_some(&self.dataset.statistics.values)
    }

    fn source_summary(
        &self,
        predicate: Self::Id,
        graph: GraphMatch<Self::Id>,
        stream: crate::StatisticsStream,
    ) -> Result<Option<crate::source::SourceSummary>, Self::ReadError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(Some(
            self.dataset
                .statistics
                .values
                .source_summary(predicate, graph, stream),
        ))
    }

    fn source_statement_count(&self) -> Result<Option<u128>, Self::ReadError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(Some(self.dataset.statistics.values.statement_count()))
    }

    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.dataset.pages.iter().flat_map(move |slot| {
            self.page(slot.id).into_iter().flat_map(move |page| {
                page.reifier_quads()
                    .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
            })
        })
    }

    fn reifier_quads_of(
        &self,
        reifier: GlobalTermId,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Per-page narrowing, shaped exactly like `annotations_of_with_graph` below: a
        // page is skipped BEFORE it is requested unless its sealed `PageSummary`
        // proves it owns at least one REIFIER row for this term
        // (`reifier_rows(local) > 0`) — role-agnostic term-table presence (`to_local`
        // alone) is not enough, since a page can mention a term only in its base-quad
        // table. A page that clears the check addresses its contiguous run in
        // `O(log n)` (`RdfDataset::reifier_quads_of`). Page order and within-page
        // frozen order are unchanged, so the row stream is identical to the trait
        // default's filter over `reifier_quads`.
        self.dataset.pages.iter().flat_map(move |slot| {
            slot.translation
                .to_local(reifier)
                .filter(|&local| slot.translation.summary().reifier_rows(local) > 0)
                .into_iter()
                .flat_map(move |local_reifier| {
                    self.page(slot.id).into_iter().flat_map(move |page| {
                        page.reifier_quads_of(local_reifier)
                            .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
                    })
                })
        })
    }

    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.dataset.pages.iter().flat_map(move |slot| {
            self.page(slot.id).into_iter().flat_map(move |page| {
                page.annotation_quads()
                    .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
            })
        })
    }

    fn annotations_of_with_graph(
        &self,
        reifier: GlobalTermId,
    ) -> impl Iterator<Item = (GlobalTermId, GlobalTermId, Option<GlobalTermId>)> + '_ {
        // A page is skipped BEFORE it is requested unless its sealed `PageSummary`
        // proves it owns at least one ANNOTATION row for this term
        // (`annotation_rows(local) > 0`) — see `reifier_quads_of` above for why mere
        // `to_local` presence is not enough.
        self.dataset.pages.iter().flat_map(move |slot| {
            slot.translation
                .to_local(reifier)
                .filter(|&local| slot.translation.summary().annotation_rows(local) > 0)
                .into_iter()
                .flat_map(move |local_reifier| {
                    self.page(slot.id).into_iter().flat_map(move |page| {
                        page.annotations_of_with_graph(local_reifier).map(
                            move |(predicate, object, graph)| {
                                (
                                    slot.translation.to_global(predicate),
                                    slot.translation.to_global(object),
                                    graph.map(|id| slot.translation.to_global(id)),
                                )
                            },
                        )
                    })
                })
        })
    }

    /// Narrows the candidate page set to the REIFIER stream's graph postings before
    /// any page is requested — see [`DatasetView::reifier_quads_in_graph`] for the
    /// contract this satisfies. Goes through `self.page`, so the sticky-failure gate
    /// and the page/byte budget still charge for every page this actually visits.
    fn reifier_quads_in_graph(
        &self,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // An override, not a new obligation (see the trait's doc comment): narrows the
        // candidate page set to the REIFIER stream's graph postings before any page is
        // requested, exactly as `quads_for_pattern` narrows on the base-quad postings.
        // Soundness: a page absent from `g`'s reifier posting list has zero reifier
        // rows in that graph (per `GraphPageIndex::derive`), so it can contribute
        // nothing. A listed page may also hold reifier rows in OTHER graphs, so the
        // per-row `g.matches` filter still runs after materialization — narrowing
        // chooses pages, it does not replace the row predicate. Goes through
        // `self.page`, so the sticky failure gate and the page/byte budget charging
        // still apply.
        let page_count =
            u64::try_from(self.dataset.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages_for_stream(
            self.dataset.graph_index(),
            page_count,
            g,
            PageStream::Reifier,
        )
        .flat_map(move |page_id| {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.dataset.pages[index];
            self.page(slot.id).into_iter().flat_map(move |page| {
                page.reifier_quads()
                    .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
                    .filter(move |quad| g.matches(quad.g))
            })
        })
    }

    /// See [`reifier_quads_in_graph`](DatasetView::reifier_quads_in_graph) above: same
    /// narrowing and the same sticky-gate/budget discipline, over the ANNOTATION
    /// stream's graph postings instead.
    fn annotation_quads_in_graph(
        &self,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // See `reifier_quads_in_graph` above: same narrowing and the same sticky-gate/
        // budget-charging discipline (via `self.page`), over the ANNOTATION stream's
        // graph postings instead.
        let page_count =
            u64::try_from(self.dataset.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages_for_stream(
            self.dataset.graph_index(),
            page_count,
            g,
            PageStream::Annotation,
        )
        .flat_map(move |page_id| {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.dataset.pages[index];
            self.page(slot.id).into_iter().flat_map(move |page| {
                page.annotation_quads()
                    .map(move |quad| quad.map_ids(|id| slot.translation.to_global(id)))
                    .filter(move |quad| g.matches(quad.g))
            })
        })
    }

    fn annotation_quads_for_range<'a>(
        &'a self,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
        range: &'a crate::AnnotationValueRange<'a>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + 'a {
        self.annotation_quads_for_range_owned(predicate, object, graph, range)
    }

    /// Every named graph any page declares, including ones a page leaves empty or
    /// names only from a reifier/annotation row — see [`DatasetView::named_graphs`]
    /// for why this membership widening over the trait default matters for `GRAPH
    /// ?g`. On a healthy view this costs an O(1) charge and materializes no page: the
    /// answer is folded from each page's sealed `PageSummary` alone. The sticky-
    /// failure gate still applies on a view already carrying a fault.
    fn named_graphs(&self) -> impl Iterator<Item = GlobalTermId> + '_ {
        // O(1) charge, no page materialized on a healthy view: `GraphPageIndex::keys`
        // is already every named graph any page knows about (declared-empty graphs
        // included), ascending by `GlobalTermId` and deduplicated, folded from each
        // page's sealed `PageSummary` alone.
        //
        // Order: ascending `GlobalTermId`, which is INTERN order — page-arrival order,
        // then within-page local order — not canonical `TermValue` order. The two
        // coincide only after `compact()` (clause G2). This matches what the trait
        // default already produced here (it collected the same ids into a
        // `BTreeSet<Self::Id>`), so this override changes MEMBERSHIP, not order.
        //
        // Membership is a deliberate fix, not a side effect: SPARQL 1.1 §8.3 and §18.6
        // range `GRAPH ?g` over every named graph in the active dataset, including ones
        // with no matching triples. The default derives graphs only from `quads()`, so
        // it misses a graph a page declares but leaves empty, or one named only by a
        // reifier or annotation side-table row. Each page's own
        // `RdfDataset::named_graphs()` already unions declared graphs with the graph
        // slots of quads, reifiers, and annotations; this override brings the composed
        // paged surface into line with that per-page answer, and with
        // `RdfDataset`/`CompositeDatasetView`.
        //
        // The sticky-failure gate still applies: every other egress on this type funnels
        // through `PagedQueryView::page`, which yields nothing once `self.failed()` is
        // true, so a terminal operational error must not let this metadata-only path
        // keep yielding graph ids. `graph_index()` reads no page and cannot itself fail,
        // so the gate is applied explicitly here rather than by `page`.
        let live = self.read_error().is_none();
        self.dataset
            .graph_index()
            .keys()
            .iter()
            .copied()
            .take(if live { usize::MAX } else { 0 })
    }

    /// Membership in [`named_graphs`](DatasetView::named_graphs): a binary search of
    /// the same graph-index keys, behind the same sticky-failure gate.
    fn has_named_graph(&self, graph: GlobalTermId) -> bool {
        self.read_error().is_none()
            && self
                .dataset
                .graph_index()
                .keys()
                .binary_search(&graph)
                .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use crate::TermFactory;
    use crate::ir::RdfDatasetBuilder;

    use super::super::PageProvider;
    use super::*;

    // Count the actual stream-admission boundary, without a shipping metrics API.
    thread_local! {
        static SUMMARY_VISITS: std::cell::Cell<[usize; 3]> = const {
            std::cell::Cell::new([0; 3])
        };
    }

    pub(super) fn record_admission(stream: PageStream) {
        SUMMARY_VISITS.with(|counts| {
            let mut visits = counts.get();
            visits[stream as usize] += 1;
            counts.set(visits);
        });
    }

    fn take_visits() -> [usize; 3] {
        SUMMARY_VISITS.with(|counts| counts.replace([0; 3]))
    }

    fn stream_page(index: usize, stream: PageStream, named: bool) -> Arc<RdfDataset> {
        let mut builder = RdfDatasetBuilder::new();
        let s = builder
            .intern_iri(&format!("http://example.org/s{index}"))
            .unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let o = builder
            .intern_value(&crate::term_fixture::triple_chain(1))
            .unwrap();
        let g = named.then(|| builder.intern_iri("http://example.org/g").unwrap());
        match stream {
            PageStream::Base => builder.push_quad(s, p, o, g).unwrap(),
            PageStream::Reifier => builder.push_reifier_in_graph(s, o, g).unwrap(),
            PageStream::Annotation => builder.push_annotation_in_graph(s, p, o, g).unwrap(),
        }
        builder.freeze().unwrap()
    }

    fn seal_pages(pages: Vec<Arc<RdfDataset>>) -> Arc<PagedDataset> {
        Arc::new(
            PagedDataset::from_provider(Arc::new(super::super::InMemoryPageProvider::new(pages)))
                .unwrap(),
        )
    }

    #[test]
    fn sparse_stream_ranges_and_estimates_visit_only_graph_postings() {
        for padding in [0, 32, 512] {
            for named in [false, true] {
                // Unrelated pages share no rows in the target graph; the fixed
                // three-page layer has one row of each stream in that graph.
                let pages = (0..padding * 2 + 3)
                    .map(|i| {
                        if (padding..padding + 3).contains(&i) {
                            let stream = [
                                PageStream::Base,
                                PageStream::Reifier,
                                PageStream::Annotation,
                            ][i - padding];
                            stream_page(i, stream, named)
                        } else {
                            stream_page(i, PageStream::Base, !named)
                        }
                    })
                    .collect();
                let paged = seal_pages(pages);
                let g = if named {
                    GraphMatch::Named(
                        paged
                            .dictionary()
                            .term_id_by_value(&TermValue::iri("http://example.org/g"))
                            .unwrap(),
                    )
                } else {
                    GraphMatch::Default
                };
                let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
                for stream in [
                    PageStream::Base,
                    PageStream::Reifier,
                    PageStream::Annotation,
                ] {
                    take_visits();
                    for _ in 0..8 {
                        let rows = view
                            .stream_pattern_range(stream, None, None, None, g, padding..padding + 3)
                            .collect::<Vec<_>>();
                        assert_eq!(rows.len(), 1);
                        assert_eq!(rows[0].0, PageId((padding + stream as usize) as u64));
                    }
                    let visits = take_visits();
                    eprintln!(
                        "sparse pages={} named={named} stream={stream:?} visits={visits:?}",
                        padding * 2 + 3
                    );
                    assert_eq!(visits[stream as usize], 8);
                    assert_eq!(view.stream_estimate(stream, None, None, None, g), 1);
                    assert_eq!(take_visits()[stream as usize], 1);
                    assert_eq!(
                        view.stream_pattern_range(
                            stream,
                            None,
                            None,
                            None,
                            GraphMatch::Any,
                            padding..padding + 3
                        )
                        .count(),
                        1
                    );
                    assert_eq!(take_visits()[stream as usize], 3);
                    assert_eq!(
                        view.stream_pattern_range(stream, None, None, None, g, padding..padding)
                            .count(),
                        0
                    );
                    assert_eq!(take_visits(), [0; 3]);
                }
            }
        }
    }

    #[test]
    fn plain_rdf_logical_drain_does_not_probe_reifier_page_summaries() {
        for layers in [1, 8, 32] {
            let sources = (0..layers)
                .map(|i| {
                    seal_pages(vec![
                        stream_page(i * 2, PageStream::Base, false),
                        stream_page(i * 2 + 1, PageStream::Base, true),
                    ])
                })
                .collect();
            let snapshot = super::super::PagedStack::new(sources)
                .unwrap()
                .snapshot()
                .unwrap();
            let view = snapshot.query_view(PagedQueryLimits::UNBOUNDED);
            for _ in 0..2 {
                take_visits();
                assert_eq!(view.quads().count(), layers * 2);
                let visits = take_visits();
                eprintln!(
                    "plain layers={layers} pages={} rows={} visits={visits:?}",
                    layers * 2,
                    layers * 2
                );
                assert_eq!(visits[PageStream::Reifier as usize], 0);
                assert!(matches!(
                    view.operation_status(),
                    ViewOperationStatus::Ready { .. }
                ));
            }
        }
    }

    #[test]
    fn page_storage_refusals_retain_the_page_and_operation() {
        use super::super::PageSummaryError;
        use purrdf_lex::allocation::StorageError;
        for cause in [
            PageSummaryError::Storage(StorageError::AdmissionFailed),
            PageSummaryError::IdentityStorage(StorageError::AllocationFailed),
        ] {
            let page = PageId(37);
            let fault = PageFault::summary(page, cause);
            assert_eq!(fault.kind.label(), "storage refusal");
            let error = PagedQueryError::from(fault);
            assert!(
                matches!(error, PagedQueryError::Summary { page: id, cause: original } if id == page && original == cause)
            );
        }
    }
    #[test]
    fn paged_reads_distinguish_colliding_accounting_with_matching_counts() {
        use crate::source::{SourceRowRef, additive_collision, with_asserted_record_fixture};
        use purrdf_lex::allocation::{Memory, Resident};

        let subjects = [
            TermValue::iri("https://example.org/s1"),
            TermValue::iri("https://example.org/s2"),
        ];
        let predicate = TermValue::iri("https://example.org/p");
        let objects = [
            TermValue::iri("https://example.org/o1"),
            TermValue::iri("https://example.org/o2"),
        ];
        let (left, right) = additive_collision();
        let digests = [left[0], right[0], right[1], left[1]];
        let entries = std::array::from_fn(|index| {
            let row = SourceRowRef {
                subject: &subjects[index / 2],
                predicate: &predicate,
                object: &objects[index % 2],
                graph: None,
            };
            let digest = row.hashes(&mut Memory::new(&mut Resident)).unwrap()[0];
            (digest, digests[index])
        });
        with_asserted_record_fixture(entries, || {
            let build = |matching: [usize; 2]| {
                let mut builder = RdfDatasetBuilder::new();
                let s = subjects
                    .each_ref()
                    .map(|term| builder.intern_value(term).unwrap());
                let p = builder.intern_value(&predicate).unwrap();
                let o = objects
                    .each_ref()
                    .map(|term| builder.intern_value(term).unwrap());
                for (subject, object) in s.into_iter().zip(matching) {
                    builder.push_quad(subject, p, o[object], None).unwrap();
                }
                builder.freeze().unwrap()
            };
            let honest = build([0, 1]);
            let substituted = build([1, 0]);
            assert_eq!(
                PageSummary::digest_of(&honest).unwrap(),
                PageSummary::digest_of(&substituted).unwrap(),
                "both matchings have the same summaries and additive accounting"
            );
            let sealed = seal_pages(vec![honest]);
            sealed.verify_parts().unwrap();
            let admitted = sealed.query_view(PagedQueryLimits::UNBOUNDED);
            assert_eq!(admitted.quads().count(), 2);
            assert!(matches!(
                admitted.operation_status(),
                ViewOperationStatus::Ready { .. }
            ));

            let (dictionary, generation, parts) = sealed.to_parts();
            let provider =
                super::super::InMemoryPageProvider::with_generation(vec![substituted], generation);
            let warm = PagedDataset::from_parts(dictionary, Arc::new(provider), generation, parts)
                .unwrap();
            // The cold pass compares full statistics, including source row
            // addresses. Query admission compares the accounting fingerprint
            // before checking the separate content identity.
            let verification = warm.verify_parts().expect_err("different content");
            assert!(
                matches!(
                    &verification,
                    crate::PagedFreezeError::SummaryDrift {
                        page: PageId(0),
                        cause: crate::PageDrift::Field(crate::PageSummaryField::Statistics),
                    }
                ),
                "{verification:?}"
            );
            let view = warm.query_view(PagedQueryLimits::UNBOUNDED);
            assert_eq!(view.quads().count(), 0);
            assert!(matches!(
                view.operation_status(),
                ViewOperationStatus::Failed {
                    error: PagedQueryError::Summary {
                        page: PageId(0),
                        cause: super::super::PageSummaryError::IdentityMismatch { expected, actual },
                    }, ..
                } if expected != actual
            ));
        });
    }

    struct MutableGenerationProvider {
        page: Arc<RdfDataset>,
        generation: AtomicU64,
        generation_reads: AtomicUsize,
    }

    impl PageProvider for MutableGenerationProvider {
        fn page_count(&self) -> u64 {
            1
        }

        fn generation(&self) -> PageGeneration {
            self.generation_reads.fetch_add(1, Ordering::Relaxed);
            PageGeneration(self.generation.load(Ordering::Relaxed))
        }

        fn materialize(&self, _page: PageId) -> Result<PageMaterialization, PageFault> {
            Ok(PageMaterialization::new(
                self.page.clone(),
                PageGeneration(self.generation.load(Ordering::Relaxed)),
                11,
            ))
        }
    }

    fn page() -> Arc<RdfDataset> {
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/s").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let object = builder.intern_iri("http://example.org/o").unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
        builder.freeze().expect("valid test page")
    }

    #[test]
    fn statistics_point_reads_latch_generation_drift() {
        let provider = Arc::new(MutableGenerationProvider {
            page: page(),
            generation: AtomicU64::new(1),
            generation_reads: AtomicUsize::new(0),
        });
        let paged = PagedDataset::from_provider(provider.clone()).unwrap();
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
        assert!(view.statistics().is_some());
        provider.generation.store(2, Ordering::Relaxed);
        assert!(view.statistics().is_none());
        let cause = view.read_error().expect("metadata read latches the drift");
        provider.generation.store(1, Ordering::Relaxed);
        assert!(view.statistics().is_none());
        assert_eq!(view.read_error(), Some(cause));
    }

    #[test]
    fn debug_is_non_blocking_and_has_no_operational_side_effects() {
        let provider = Arc::new(MutableGenerationProvider {
            page: page(),
            generation: AtomicU64::new(1),
            generation_reads: AtomicUsize::new(0),
        });
        let paged = PagedDataset::from_provider(provider.clone()).expect("seal generation one");
        let generation_reads_after_seal = provider.generation_reads.load(Ordering::Relaxed);
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);

        let state = lock_read_state(&view.state);
        let locked_debug = format!("{view:?}");
        assert!(locked_debug.contains("<locked>"));
        drop(state);
        assert_eq!(
            provider.generation_reads.load(Ordering::Relaxed),
            generation_reads_after_seal,
            "formatting while locked must not query the provider"
        );

        provider.generation.store(2, Ordering::Relaxed);
        let unlocked_debug = format!("{view:?}");
        assert!(unlocked_debug.contains("evidence"));
        assert!(unlocked_debug.contains("error: None"));
        assert_eq!(
            provider.generation_reads.load(Ordering::Relaxed),
            generation_reads_after_seal,
            "formatting while unlocked must not query the provider"
        );

        provider.generation.store(1, Ordering::Relaxed);
        assert!(matches!(
            view.operation_status(),
            ViewOperationStatus::Ready { .. }
        ));
    }
}
