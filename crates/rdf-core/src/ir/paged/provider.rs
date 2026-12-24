// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Demand-paging contracts for [`PagedDataset`](super::PagedDataset).
//!
//! A provider identifies one immutable snapshot with [`PageGeneration`] and returns
//! each page's dataset, generation, and byte charge together in a single
//! [`PageMaterialization`]. Keeping those facts atomic is what lets a query refuse a
//! generation change or enforce an exact byte budget without treating an unavailable
//! page as an absent RDF fact.
//!
//! Nothing here touches `std::fs`, threads, clocks, or randomness. Durable storage,
//! cancellation sources, and deadlines belong to provider implementations outside
//! PurRDF; this module only carries their typed outcomes and remains
//! `wasm32-unknown-unknown` compatible.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::governor::StopCause;
use crate::ir::{RdfDataset, TermId, TermRef};

/// A dense page ordinal. Pages of a [`PagedDataset`](super::PagedDataset) are
/// numbered `0..page_count` and iterated in ascending [`PageId`] order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct PageId(pub u64);

/// The immutable provider snapshot to which page translations and byte metadata
/// belong.
///
/// A provider must change this value whenever any page's RDF value, local term-id
/// layout, or charged byte length changes. It need not be consecutive; equality is
/// the only semantic operation PurRDF performs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct PageGeneration(pub u64);

impl PageGeneration {
    /// The generation used by the in-memory reference providers unless a caller
    /// supplies another value.
    pub const INITIAL: Self = Self(0);
}

impl std::fmt::Display for PageGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The typed reason a provider could not produce a valid page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageFaultKind {
    /// The provider failed to materialize the page for an implementation-specific
    /// reason such as I/O, authentication, or a missing object.
    Provider,
    /// A stack source failed to supply its original page.
    SourcePage {
        /// Chronological layer ordinal.
        source: u64,
        /// Requested page in the source before remapping.
        original: PageId,
        /// Original failure or the storage refusal while retaining it.
        cause: Result<
            purrdf_lex::allocation::Shared<PageFault>,
            purrdf_lex::allocation::SharedAllocError,
        >,
    },
    /// Original provider read or decoding failure.
    ProviderRead(super::PageReadCause),
    /// Invalid provider data with a native cause.
    InvalidNative(super::PageReadCause),
    /// The materialized page belongs to a different immutable snapshot.
    StaleGeneration {
        /// The generation captured for the paged dataset or query operation.
        expected: PageGeneration,
        /// The generation returned by the provider.
        actual: PageGeneration,
    },
    /// A host-supplied stop signal fired: the caller cancelled the operation, or a
    /// host-owned deadline expired. A provider reports the host's measurement; nothing
    /// in this crate reads a clock (see [`crate::StopCause`]).
    Stopped(StopCause),
    /// The provider returned data or metadata that violates the sealed page
    /// contract.
    InvalidData,
    /// The materialized data differs from its seal.
    Drift(super::PageDrift),
    /// The requested ordinal lies outside this provider's table.
    OutOfRange {
        /// Original local index, before a stack or subset remaps the page.
        index: usize,
        /// Number of accessible pages.
        count: usize,
        /// Whether the index addressed a subset table.
        subset: bool,
    },
    /// A page could not supply a certified summary.
    Summary(super::PageSummaryError),
}

impl PageFaultKind {
    /// A stable diagnostic label for this fault category.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::SourcePage {
                cause: Ok(fault), ..
            } => fault.kind.label(),
            Self::SourcePage { cause: Err(_), .. } => "storage refusal",
            Self::ProviderRead(cause) | Self::InvalidNative(cause) if cause.storage_refused() => {
                "storage refusal"
            }
            Self::Provider | Self::ProviderRead(_) | Self::OutOfRange { .. } => "provider failure",
            Self::InvalidNative(_) => "invalid page data",
            Self::StaleGeneration { .. } => "stale generation",
            Self::Stopped(cause) => cause.label(),
            Self::Summary(
                super::PageSummaryError::Storage(_) | super::PageSummaryError::IdentityStorage(_),
            ) => "storage refusal",
            Self::InvalidData | Self::Drift(_) | Self::Summary(_) => "invalid page data",
        }
    }
}

/// A page could not be materialized as part of the requested snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageFault {
    /// The logical page whose materialization failed.
    pub page: PageId,
    /// The typed failure category.
    pub kind: PageFaultKind,
    /// Original external detail. Native failures carry their evidence in the kind.
    pub message: Box<str>,
}

impl PageFault {
    pub(super) fn source_page(page: PageId, source: u64, original: PageId, fault: Self) -> Self {
        let cause = purrdf_lex::allocation::Shared::try_new(fault);
        Self {
            page,
            kind: PageFaultKind::SourcePage {
                source,
                original,
                cause,
            },
            message: Box::default(),
        }
    }

    fn out_of_range(page: PageId, index: usize, count: usize, subset: bool) -> Self {
        Self {
            page,
            kind: PageFaultKind::OutOfRange {
                index,
                count,
                subset,
            },
            message: Box::default(),
        }
    }

    /// Preserve a boxed provider failure or the refusal to retain its ownership.
    #[must_use]
    pub fn provider_read(page: PageId, cause: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self {
            page,
            kind: PageFaultKind::ProviderRead(super::PageReadCause::boxed(cause)),
            message: Box::default(),
        }
    }

    /// Preserve a native decoding failure or its storage refusal.
    #[must_use]
    pub fn provider_native(
        page: PageId,
        cause: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        Self {
            page,
            kind: PageFaultKind::ProviderRead(super::PageReadCause::native(cause)),
            message: Box::default(),
        }
    }

    /// Report a typed semantic refusal from a provider's own data checks.
    #[must_use]
    pub fn invalid_native(
        page: PageId,
        cause: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        Self {
            page,
            kind: PageFaultKind::InvalidNative(super::PageReadCause::native(cause)),
            message: Box::default(),
        }
    }

    pub(super) fn drift(page: PageId, cause: super::PageDrift) -> Self {
        Self {
            page,
            kind: PageFaultKind::Drift(cause),
            message: Box::default(),
        }
    }

    pub(super) fn summary(page: PageId, error: super::PageSummaryError) -> Self {
        Self {
            page,
            kind: PageFaultKind::Summary(error),
            message: Box::default(),
        }
    }

    /// Construct a provider/materialization failure.
    pub fn provider(page: PageId, message: impl Into<Box<str>>) -> Self {
        Self {
            page,
            kind: PageFaultKind::Provider,
            message: message.into(),
        }
    }

    /// Construct a snapshot-generation mismatch.
    #[must_use]
    pub fn stale_generation(
        page: PageId,
        expected: PageGeneration,
        actual: PageGeneration,
    ) -> Self {
        Self {
            page,
            kind: PageFaultKind::StaleGeneration { expected, actual },
            message: Box::default(),
        }
    }

    /// Construct a host-reported cancellation.
    pub fn cancelled(page: PageId, message: impl Into<Box<str>>) -> Self {
        Self {
            page,
            kind: PageFaultKind::Stopped(StopCause::Cancelled),
            message: message.into(),
        }
    }

    /// Construct a host-reported deadline failure.
    pub fn deadline_exceeded(page: PageId, message: impl Into<Box<str>>) -> Self {
        Self {
            page,
            kind: PageFaultKind::Stopped(StopCause::Deadline),
            message: message.into(),
        }
    }

    /// Construct an invalid/corrupt page-data failure.
    pub fn invalid_data(page: PageId, message: impl Into<Box<str>>) -> Self {
        Self {
            page,
            kind: PageFaultKind::InvalidData,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PageFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} materializing page {}: ",
            self.kind.label(),
            self.page.0,
        )?;
        match &self.kind {
            PageFaultKind::SourcePage {
                source,
                original,
                cause,
            } => {
                write!(f, "source {source}, original page {}: ", original.0)?;
                match cause {
                    Ok(fault) => std::fmt::Display::fmt(fault.as_ref(), f),
                    Err(error) => error.fmt(f),
                }
            }
            PageFaultKind::OutOfRange {
                index,
                count,
                subset,
            } => {
                let prefix = if *subset { "subset " } else { "" };
                write!(f, "{prefix}page index {index} out of range 0..{count}")
            }
            PageFaultKind::StaleGeneration { expected, actual } => write!(
                f,
                "page belongs to generation {actual}, but generation {expected} was requested"
            ),
            PageFaultKind::ProviderRead(cause) | PageFaultKind::InvalidNative(cause) => {
                std::fmt::Display::fmt(cause.error(), f)
            }
            PageFaultKind::Summary(cause) => cause.fmt(f),
            PageFaultKind::Drift(cause) => cause.fmt(f),
            _ => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for PageFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            PageFaultKind::ProviderRead(cause) | PageFaultKind::InvalidNative(cause) => {
                Some(cause.error())
            }
            PageFaultKind::SourcePage { cause, .. } => match cause {
                Ok(fault) => Some(fault.as_ref()),
                Err(error) => Some(error),
            },
            PageFaultKind::Summary(cause) => Some(cause),
            PageFaultKind::Drift(cause) => Some(cause),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for PageFaultKind {
    purrdf_hash::error_visit! {
        SourcePage{source,original,cause}=>"page-source"{
            "source"=>Unsigned(u128::from(*source)), "original"=>Unsigned(u128::from(original.0)),
            "cause"=>Value(match cause{
                Ok(fault)=>purrdf_hash::error::ErrorValue::Cause(fault.as_ref()),
                Err(error)=>purrdf_hash::error::ErrorValue::Cause(error),
            }),
        },
        Provider => "page-provider" {},
        ProviderRead(cause) => "page-provider-read" {
            "cause" => Value(cause.structured().map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Cause)),
        },
        InvalidNative(cause) => "page-invalid-native" {
            "cause" => Value(cause.structured().map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Cause)),
        },
        OutOfRange { index, count, subset } => "page-out-of-range" {
            "index" => Unsigned(*index as u128), "count" => Unsigned(*count as u128),
            "subset" => Boolean(*subset),
        },
        InvalidData => "page-invalid-data" {},
        Drift(cause) => "page-drift" { "cause" => Cause(cause) },
        Summary(cause)=>"page-summary"{"cause"=>Cause(cause)},
        StaleGeneration { expected, actual } => "page-stale-generation" {
            "expected" => Unsigned(u128::from(expected.0)), "actual" => Unsigned(u128::from(actual.0)),
        },
        Stopped(cause) => "page-stopped" { "cause" => Record(cause) },
    }
}

impl purrdf_hash::error::StructuredError for PageFault {
    purrdf_hash::error_visit! {
        @record self { page, kind, message } => "page-fault" {
            "page" => Unsigned(u128::from(self.page.0)),
            "kind" => Record(&self.kind), "message" => Message(&self.message),
        }
    }
}

/// One atomic page-materialization result.
///
/// `generation` certifies which immutable snapshot produced `dataset`; `byte_len`
/// is the deterministic charge applied when a query first admits this page. A
/// durable provider should report the actual bytes it had to materialize. Reference
/// in-memory providers use a stable, platform-independent logical RDF size.
#[derive(Debug, Clone)]
pub struct PageMaterialization {
    /// The frozen page dataset.
    pub dataset: Arc<RdfDataset>,
    /// The immutable snapshot that produced the page.
    pub generation: PageGeneration,
    /// The provider-defined deterministic byte charge for this page.
    pub byte_len: u64,
}

impl PageMaterialization {
    /// Construct a materialization with provider-reported metadata.
    #[must_use]
    pub const fn new(dataset: Arc<RdfDataset>, generation: PageGeneration, byte_len: u64) -> Self {
        Self {
            dataset,
            generation,
            byte_len,
        }
    }

    /// Construct the deterministic reference charge used for an in-memory page.
    #[must_use]
    pub fn in_memory(dataset: Arc<RdfDataset>, generation: PageGeneration) -> Self {
        let byte_len = logical_rdf_byte_len(&dataset);
        Self::new(dataset, generation, byte_len)
    }
}

/// The demand-paging boundary between a [`PagedDataset`](super::PagedDataset) and
/// its frozen [`RdfDataset`] pages.
///
/// # Contract
///
/// - [`generation`](PageProvider::generation) identifies the provider's current
///   immutable snapshot. It changes whenever page content, local term ids, or byte
///   charges change.
/// - [`materialize`](PageProvider::materialize) returns dataset, generation, and byte
///   charge atomically. Repeated calls for the same page and generation must return
///   RDF-value-identical datasets with identical local term layout and byte charge.
/// - The trait is `Send + Sync`; callers may share a provider across query operations.
///
/// A provider may succeed during sealing and fail on a later materialization. Query
/// such a provider through [`PagedDataset::query_view`](super::PagedDataset::query_view)
/// and a [`FallibleDatasetView`](crate::FallibleDatasetView)-aware execution boundary.
/// Direct `DatasetView` use of `PagedDataset` is reserved for providers that guarantee
/// infallible re-materialization after sealing.
pub trait PageProvider: Send + Sync {
    /// The number of dense pages in the current snapshot.
    fn page_count(&self) -> u64;

    /// The provider's current immutable snapshot generation.
    fn generation(&self) -> PageGeneration;

    /// Check the complete descriptor pinned by an operation, without reading pages.
    /// Composed providers override this to check every retained source descriptor
    /// directly, including sources with no pages.
    ///
    /// # Errors
    /// Returns typed generation or page-count drift. A successful checkpoint is
    /// required even for an operation that reads no pages.
    fn check_snapshot(
        &self,
        expected: PageGeneration,
        page_count: u64,
    ) -> Result<(), super::PagedQueryError> {
        let actual = self.generation();
        if actual != expected {
            return Err(super::PagedQueryError::StaleGeneration {
                page: None,
                expected,
                actual,
            });
        }
        let actual = self.page_count();
        if actual != page_count {
            return Err(super::PagedQueryError::PageCountMismatch {
                expected: page_count,
                actual,
            });
        }
        Ok(())
    }

    /// Supply one page to sealing, cold verification, and direct or stacked queries.
    ///
    /// # Errors
    /// Return a [`PageFault`] with the original provider cause on failure.
    /// Use [`PageFault::provider_read`] for boxed errors, [`PageFault::provider_native`]
    /// for native causes and [`PageFault::invalid_native`] for invalid page data.
    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault>;
}

/// The trivial reference provider: every page is already resident in memory.
#[derive(Debug)]
pub struct InMemoryPageProvider {
    generation: PageGeneration,
    pages: Box<[PageMaterialization]>,
}

impl InMemoryPageProvider {
    /// Wrap frozen pages at [`PageGeneration::INITIAL`] using the deterministic
    /// reference byte charge.
    #[must_use]
    pub fn new(pages: Vec<Arc<RdfDataset>>) -> Self {
        Self::with_generation(pages, PageGeneration::INITIAL)
    }

    /// Wrap frozen pages at an explicit generation using the deterministic reference
    /// byte charge.
    #[must_use]
    pub fn with_generation(pages: Vec<Arc<RdfDataset>>, generation: PageGeneration) -> Self {
        let pages = pages
            .into_iter()
            .map(|dataset| PageMaterialization::in_memory(dataset, generation))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { generation, pages }
    }

    /// Wrap frozen pages with explicit deterministic byte charges.
    ///
    /// This is useful for tests and for in-memory mirrors that must preserve the
    /// accounting of an external store. The tuple order defines dense page ids.
    #[must_use]
    pub fn with_byte_lengths(
        pages: Vec<(Arc<RdfDataset>, u64)>,
        generation: PageGeneration,
    ) -> Self {
        let pages = pages
            .into_iter()
            .map(|(dataset, byte_len)| PageMaterialization::new(dataset, generation, byte_len))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { generation, pages }
    }
}

impl PageProvider for InMemoryPageProvider {
    fn page_count(&self) -> u64 {
        u64::try_from(self.pages.len()).expect("resident page count fits u64")
    }

    fn generation(&self) -> PageGeneration {
        self.generation
    }

    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault> {
        let index = usize::try_from(page.0).map_err(|_| {
            PageFault::invalid_data(page, "page does not address a local provider buffer")
        })?;
        self.pages
            .get(index)
            .cloned()
            .ok_or_else(|| PageFault::out_of_range(page, index, self.pages.len(), false))
    }
}

/// A provider exposing a subset of another provider's pages under fresh dense ids.
pub struct SubsetPageProvider {
    inner: Arc<dyn PageProvider>,
    indices: Box<[PageId]>,
}

impl std::fmt::Debug for SubsetPageProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubsetPageProvider")
            .field("indices", &self.indices)
            .finish_non_exhaustive()
    }
}

impl SubsetPageProvider {
    /// Expose `indices` from `inner` as pages `0..indices.len()` in the given order.
    #[must_use]
    pub fn new(inner: Arc<dyn PageProvider>, indices: Vec<PageId>) -> Self {
        Self {
            inner,
            indices: indices.into_boxed_slice(),
        }
    }
}

impl PageProvider for SubsetPageProvider {
    fn page_count(&self) -> u64 {
        u64::try_from(self.indices.len()).expect("resident page count fits u64")
    }

    fn generation(&self) -> PageGeneration {
        self.inner.generation()
    }

    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault> {
        let index = usize::try_from(page.0).map_err(|_| {
            PageFault::invalid_data(page, "page does not address a local provider buffer")
        })?;
        let Some(&original) = self.indices.get(index) else {
            return Err(PageFault::out_of_range(
                page,
                index,
                self.indices.len(),
                true,
            ));
        };
        self.inner.materialize(original).map_err(|mut fault| {
            // The composed dataset exposes dense subset ids, so diagnostics must name
            // the page requested by its caller rather than leak the backing ordinal.
            fault.page = page;
            fault
        })
    }
}

/// A reference provider that observes demand by rebuilding each requested page and
/// incrementing an atomic hit counter.
pub struct CountingDemandProvider {
    #[allow(clippy::type_complexity)]
    thunks: Box<[Box<dyn Fn() -> Arc<RdfDataset> + Send + Sync>]>,
    generation: PageGeneration,
    hits: AtomicUsize,
}

impl std::fmt::Debug for CountingDemandProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CountingDemandProvider")
            .field("page_count", &self.thunks.len())
            .field("generation", &self.generation)
            .field("hits", &self.hits.load(Ordering::Relaxed))
            .finish()
    }
}

impl CountingDemandProvider {
    /// Wrap one deterministic rebuild thunk per page at the initial generation.
    #[must_use]
    pub fn new(thunks: Vec<Box<dyn Fn() -> Arc<RdfDataset> + Send + Sync>>) -> Self {
        Self::with_generation(thunks, PageGeneration::INITIAL)
    }

    /// Wrap one deterministic rebuild thunk per page at an explicit generation.
    #[must_use]
    pub fn with_generation(
        thunks: Vec<Box<dyn Fn() -> Arc<RdfDataset> + Send + Sync>>,
        generation: PageGeneration,
    ) -> Self {
        Self {
            thunks: thunks.into_boxed_slice(),
            generation,
            hits: AtomicUsize::new(0),
        }
    }

    /// The number of materialization calls served so far.
    #[must_use]
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }
}

impl PageProvider for CountingDemandProvider {
    fn page_count(&self) -> u64 {
        u64::try_from(self.thunks.len()).expect("resident page count fits u64")
    }

    fn generation(&self) -> PageGeneration {
        self.generation
    }

    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault> {
        let index = usize::try_from(page.0).map_err(|_| {
            PageFault::invalid_data(page, "page does not address a local provider buffer")
        })?;
        let thunk = self
            .thunks
            .get(index)
            .ok_or_else(|| PageFault::out_of_range(page, index, self.thunks.len(), false))?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        Ok(PageMaterialization::in_memory(thunk(), self.generation))
    }
}

/// A platform-independent logical size for reference in-memory accounting.
///
/// The charge covers every term's value bytes plus fixed-width structural ids, base
/// quads, reifier rows, and annotation rows. It deliberately excludes Rust object
/// layout and lazy indexes, whose sizes differ by target and query history.
fn logical_rdf_byte_len(dataset: &RdfDataset) -> u64 {
    let mut total = 0_u64;
    for index in 0..dataset.term_count() {
        let id = TermId::from_index(u32::try_from(index).expect("term count fits u32"))
            .expect("stored term index is representable");
        let term_len = match dataset.resolve(id) {
            TermRef::Iri(iri) => {
                1_u64 + u64::try_from(iri.len()).expect("an in-memory count fits u64")
            }
            TermRef::Blank { label, .. } => {
                1_u64 + u64::try_from(label.len()).expect("an in-memory count fits u64") + 4
            }
            TermRef::Literal {
                lexical,
                language,
                direction,
                ..
            } => {
                1_u64
                    + u64::try_from(lexical.len()).expect("an in-memory count fits u64")
                    + 4
                    + 1
                    + language.map_or(0, |tag| {
                        u64::try_from(tag.len()).expect("an in-memory count fits u64")
                    })
                    + 1
                    + u64::from(direction.is_some())
            }
            TermRef::Triple { .. } => 1_u64 + 12,
        };
        total = total
            .checked_add(term_len)
            .expect("logical page size fits u64");
    }

    let row_bytes = u64::try_from(dataset.quad_count())
        .expect("an in-memory count fits u64")
        .checked_mul(16)
        .and_then(|bytes| {
            bytes.checked_add(
                u64::try_from(dataset.reifier_quads().count())
                    .expect("an in-memory count fits u64")
                    .checked_mul(12)
                    .expect("reifier table size fits u64"),
            )
        })
        .and_then(|bytes| {
            bytes.checked_add(
                u64::try_from(dataset.annotation_quads().count())
                    .expect("an in-memory count fits u64")
                    .checked_mul(16)
                    .expect("annotation table size fits u64"),
            )
        })
        .expect("logical page size fits u64");
    total
        .checked_add(row_bytes)
        .expect("logical page size fits u64")
}
