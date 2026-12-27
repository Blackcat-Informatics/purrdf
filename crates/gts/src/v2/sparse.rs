// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;
use std::io;
use std::num::NonZeroU64;

use purrdf_lex::{
    allocation::try_boxed,
    cbor::{DecodeErrorKind, StructuralError},
};

use crate::FastMap;
use crate::v2::fields::{Fields, push};
use crate::v2::frame::check_content_shape;
use crate::v2::read::blob::{Pack, RecipeDeclaration, UnitDeclaration};
use crate::v2::read::summary_read::{SummaryGraphQuery, SummaryRow};
use crate::v2::rows::RowHeader;
use crate::v2::stored_reference::{self, OneTarget};
use crate::v2::{
    ContentError, DIGEST_LENGTH, FoldError, FrameField, FrameType, Header, Item, ItemKind,
    PayloadResourceError, ReadCapacity, ReadFailure, SummaryPlan, WireError,
};

mod claims;
mod frame;
mod graph;
mod input;
mod opening;
mod report;
mod unit;

use claims::Claims;
use frame::{Assembled, FrameHead, LocalFrame, Strings, predecessor, verify};
pub use graph::{RangeGraph, RangeRow, RangeTerm};
use input::{Input, ItemInput};
use opening::{IndexArea, Layout, index_area, locate};
pub use unit::RangeUnit;
use unit::{loose_unit, pack_units};

/// The reason a range read could not answer its query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RangeReason {
    /// The requested end does not have a recognized locator.
    Locator,
    /// The named index or the items following it cannot be walked.
    IndexItem,
    /// The encoded offsets are invalid or disagree with the walked suffix.
    Offsets,
    /// The advertised segment opener is unavailable or unreadable.
    Header,
    /// The predecessor or the local frame link could not verify.
    Identifier,
    /// The frame envelope, payload or content failed its local rules.
    Payload,
    /// The index's claims fail their intrinsic order or range rules.
    IndexClaims,
    /// The index covers sealed content.
    Sealed,
    /// A candidate field identifies a frame outside the reader's registry.
    FrameType,
    /// A verified frame contradicts the index claim that selected it.
    Contradiction,
    /// Reading or decoding the next range would exceed capacity.
    Capacity,
    /// A unit query has the wrong digest length.
    Query,
    /// Suppression requires unavailable bytes of a referenced value.
    Value,
    /// Covered items could not be placed at their claimed frame positions.
    Placement,
    /// The holder could not supply the selected byte range.
    Read,
}

impl thin_rust_error::StructuredError for RangeReason {
    thin_rust_error::error_visit! {
        Locator => "gts-v2-range-locator" {},
        IndexItem => "gts-v2-range-index-item" {},
        Offsets => "gts-v2-range-offsets" {},
        Header => "gts-v2-range-header" {},
        Identifier => "gts-v2-range-identifier" {},
        Payload => "gts-v2-range-payload" {},
        IndexClaims => "gts-v2-range-index-claims" {},
        Sealed => "gts-v2-range-sealed" {},
        FrameType => "gts-v2-range-frame-type" {},
        Contradiction => "gts-v2-range-contradiction" {},
        Capacity => "gts-v2-range-capacity" {},
        Query => "gts-v2-range-query" {},
        Value => "gts-v2-range-value" {},
        Placement => "gts-v2-range-placement" {},
        Read => "gts-v2-range-read" {},

    }
}

#[derive(Debug)]
enum Stop {
    Unknown(RangeReason),
    Read(io::Error),
    AddressSpace,
    Structure(StructuralError),
    DecodeResource(PayloadResourceError),
    Reserve(TryReserveError),
}

impl From<WireError> for Stop {
    fn from(_: WireError) -> Self {
        Self::Unknown(RangeReason::Payload)
    }
}

thin_rust_error::variant_from! { Stop { Reserve(TryReserveError) } }

/// The frame-local content judgement the whole reader applies to a direct
/// frame of an eligible kind: its content record and, where the kind has
/// one, its payload grammar. A refused value is a stop, never a pass.
fn judge_target_content(
    kind: FrameType,
    frame: &LocalFrame,
    registry: NonZeroU64,
) -> Result<(), Stop> {
    let mut content = frame.content();
    let payload = frame.payload();
    match kind {
        FrameType::Chunk | FrameType::Blob => {
            UnitDeclaration::read(&mut content, kind == FrameType::Blob, registry)
                .map_err(Stop::content)?;
        }
        FrameType::Recipe | FrameType::Value => {
            RecipeDeclaration::read(&mut content, kind == FrameType::Recipe, registry)
                .map_err(Stop::content)?;
        }
        FrameType::Pack => {
            Pack::from_frame(content, payload, registry).map_err(Stop::content)?;
        }
        FrameType::Terms => {
            if let Some(error) = crate::v2::terms::first_payload_fault(payload, registry) {
                return Err(Stop::content_error(error));
            }
        }
        FrameType::Quads
        | FrameType::ReifierBindings
        | FrameType::Annotations
        | FrameType::EmptyGraphs => {
            if let Some(header) = RowHeader::read_verified(kind, content, registry) {
                header
                    .and_then(|header| header.decode(payload))
                    .map_err(Stop::content_error)?;
            }
        }
        FrameType::Bindings | FrameType::Suppress => {
            content.record(1)?;
            let count = content.uint()?;
            if kind == FrameType::Bindings {
                crate::v2::references::decode_bindings(payload, count, registry).map(drop)
            } else {
                crate::v2::references::decode_suppressions(payload, count, registry).map(drop)
            }
            .map_err(Stop::content_error)?;
        }
        _ => return Err(Stop::Unknown(RangeReason::Payload)),
    }
    Ok(())
}

impl Stop {
    fn content(error: ReadFailure) -> Self {
        match error {
            ReadFailure::Content(ContentError::FormedCapacity(_)) => {
                Self::Unknown(RangeReason::Capacity)
            }
            ReadFailure::Content(ContentError::Resource(error))
            | ReadFailure::Fold(FoldError::Resource(error)) => Self::Reserve(error),
            _ => Self::Unknown(RangeReason::Payload),
        }
    }

    fn content_error(error: ContentError) -> Self {
        Self::content(ReadFailure::Content(error))
    }

    fn fold_error(error: FoldError) -> Self {
        Self::content(ReadFailure::Fold(error))
    }
}

/// The requested graph or unit within the selected segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeTarget<'a> {
    /// Rows of the default graph or the graph named by this IRI text.
    Graph(Option<&'a str>),
    /// Verified units whose digest equals these bytes.
    Unit(&'a [u8]),
}

/// Select an indexed segment and one graph or unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeQuery<'a> {
    /// Offset just after the selected segment's closing locator.
    pub segment_end: u64,
    /// Content requested from the index's covered frames.
    pub target: RangeTarget<'a>,
    /// Apply local suppressions to graph rows.
    pub suppression: bool,
}

/// The segment whose opener the range procedure reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RangeScope {
    /// Absolute offset of the segment's opener.
    pub header_offset: u64,
    /// Absolute offset of the index named by the locator.
    pub index_offset: u64,
    /// The frame count advertised by a locally verified index.
    pub frame_count: Option<u64>,
}

/// The items of an answered range query.
#[derive(Debug)]
#[non_exhaustive]
pub enum RangeContent {
    /// Verified rows and their segment-local dictionary.
    Graph(Box<RangeGraph>),
    /// Verified units in item and member order.
    Units(Vec<RangeUnit>),
}

/// The result of selecting one graph or unit through a segment's index.
#[derive(Debug)]
#[non_exhaustive]
pub struct RangeAnswer<'a> {
    /// Registry version used by the query.
    pub registry_version: u64,
    /// The capacities applied to this read.
    pub capacity: ReadCapacity,
    /// Labelling capacities carried in the answer but not applied to a sparse read.
    pub labelling: super::ReadLabellingLimits,
    /// The credits of the work budget stated in the answer's capacity.
    pub work: super::ReadWork,
    /// Bytes debited for holder reads and decompression, including debits
    /// before a refusal. A charge that exceeds the remaining budget is excluded.
    pub charged: u64,
    /// The original query.
    pub query: RangeQuery<'a>,
    /// Segment and index evidence available before any refusal.
    pub scope: Option<RangeScope>,
    /// Locally verified items or the first condition that prevented an answer.
    pub outcome: Result<RangeContent, RangeReason>,
    /// The holder failure when the outcome is `RangeReason::Read`.
    pub read_error: Option<io::Error>,
}

/// A host failure that prevents a sparse reader from returning an answer.
#[derive(Debug)]
#[non_exhaustive]
pub enum RangeReadError {
    /// A selected range cannot be represented in this address space.
    AddressSpace,
    /// Locating CBOR item structure exhausted host resources.
    Structure(StructuralError),
    /// The host could not allocate a decoded payload.
    DecodeResource(PayloadResourceError),
    /// The host could not retain query state.
    Resource(TryReserveError),
}

impl core::fmt::Display for RangeReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AddressSpace => f.write_str("the GTS range exceeds the host address space"),
            Self::Structure(error) => error.fmt(f),
            Self::DecodeResource(error) => error.fmt(f),
            Self::Resource(error) => error.fmt(f),
        }
    }
}

purrdf_lex::error_source!(RangeReadError {
    Structure,
    DecodeResource,
    Resource
});

impl thin_rust_error::StructuredError for RangeReadError {
    thin_rust_error::error_visit! {
        AddressSpace => "gts-v2-range-address-space" {},
        Structure(cause) => "gts-v2-range-structure" { "cause" => Cause(cause) },
        DecodeResource(cause) => "gts-v2-range-decode-resource" { "cause" => Cause(cause) },
        Resource(cause) => "gts-v2-range-resource" { "cause" => Cause(cause) },
    }
}

/// Use the closing index and short range reads to answer a GTS v2 query.
///
/// The holder must return exactly the requested bytes from one immutable file
/// of the supplied length. Verification covers the frames the index selects.
/// Use a whole read to establish whether the index omitted matching content.
/// # Errors
/// Returns a host resource error when the read cannot produce an answer.
pub fn read_range(
    length: u64,
    query: RangeQuery<'_>,
    capacity: ReadCapacity,
    reader: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> Result<RangeAnswer<'_>, RangeReadError> {
    read_range_with_limits(
        length,
        query,
        super::ReadLimits {
            second_generation: capacity,
            ..super::ReadLimits::default()
        },
        reader,
    )
}

/// Answer a range query with the caller's numeric P7 capacity fields.
///
/// Sparse reads do not perform generation dispatch, whole-file labelling or
/// rebuilds. Their answer retains the unused labelling and rebuild capacities
/// without applying them to selected ranges.
///
/// # Errors
/// Returns a host resource error when the read cannot produce an answer.
pub fn read_range_with_limits(
    length: u64,
    query: RangeQuery<'_>,
    limits: super::ReadLimits,
    reader: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> Result<RangeAnswer<'_>, RangeReadError> {
    let capacity = limits.second_generation;
    let mut read = QueryRead {
        input: Input::new(reader, capacity.payload.decoded_bytes_per_read),
        length,
        capacity,
        query,
        scope: None,
    };
    let (outcome, read_error) = range_outcome(read.answer())?;
    Ok(RangeAnswer {
        registry_version: crate::v2::REGISTRY_VERSION,
        capacity,
        labelling: limits.labelling.unwrap_or_default(),
        work: limits.work,
        charged: capacity.payload.decoded_bytes_per_read - read.input.remaining,
        query,
        scope: read.scope,
        outcome,
        read_error,
    })
}

type RangeOutcome<T> = (Result<T, RangeReason>, Option<io::Error>);

/// P7 admission supplies index fields without a file or locator.
#[cfg(test)]
pub(super) fn admit_sparse_claims(
    payload: &[u8],
    structural: bool,
    count: u64,
) -> Result<(), RangeReason> {
    let registry = NonZeroU64::new(super::REGISTRY_VERSION).unwrap();
    let result =
        Claims::read(payload, registry, structural).and_then(|claims| claims.verify(count));
    range_outcome(result).unwrap().0
}

fn range_outcome<T>(result: Result<T, Stop>) -> Result<RangeOutcome<T>, RangeReadError> {
    Ok(match result {
        Ok(content) => (Ok(content), None),
        Err(Stop::Unknown(reason)) => (Err(reason), None),
        Err(Stop::Read(cause)) => (Err(RangeReason::Read), Some(cause)),
        Err(Stop::AddressSpace) => return Err(RangeReadError::AddressSpace),
        Err(Stop::Structure(cause)) => return Err(RangeReadError::Structure(cause)),
        Err(Stop::DecodeResource(cause)) => return Err(RangeReadError::DecodeResource(cause)),
        Err(Stop::Reserve(cause)) => return Err(RangeReadError::Resource(cause)),
    })
}

pub(super) struct SummaryPruning<'a> {
    pub segment_start: u64,
    pub rows: &'a [SummaryRow],
    pub plan: &'a mut SummaryPlan,
}

impl SummaryPruning<'_> {
    fn row(&self, position: u64) -> Option<&SummaryRow> {
        self.rows
            .binary_search_by_key(&position, |row| row.position)
            .ok()
            .map(|index| &self.rows[index])
    }

    fn validates(&self, placed: &PlacedIndex, scope: Option<RangeScope>) -> bool {
        if !self.plan.exclude
            || scope.is_none_or(|scope| scope.header_offset != self.segment_start)
            || self.plan.first_frame + self.plan.frame_count > placed.covered.len() as u64
        {
            return false;
        }

        // Verify the ordinary positions against the retained read facts.
        // A kept stored_reference into the interval would fetch a skipped body.
        let mut rows = self.rows.iter().peekable();
        for (position, frame) in placed.covered.iter().enumerate() {
            let position = position as u64;
            let skipped = self.plan.skips(position);
            let row = rows.next_if(|row| row.position == position);
            if !graph::is_row(frame.kind) {
                if skipped && row.is_some() {
                    return false;
                }
                continue;
            }
            let Some(row) = row else {
                return false;
            };
            if row.offset != placed.layout.items[frame.item].start
                || row.kind != frame.kind
                || (!skipped && row.reference.is_some_and(|target| self.plan.skips(target)))
            {
                return false;
            }
        }
        true
    }

    fn skipped_rows(&self, position: u64) -> Option<u64> {
        if self.plan.skips(position) {
            self.row(position).map(|row| row.count)
        } else {
            None
        }
    }
}

pub(super) type SummaryRangeOutcome = (Option<RangeScope>, RangeOutcome<RangeGraph>);

pub(super) fn scan_summary_graph(
    length: u64,
    query: SummaryGraphQuery<'_>,
    capacity: ReadCapacity,
    reader: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
    pruning: Option<SummaryPruning<'_>>,
) -> Result<SummaryRangeOutcome, RangeReadError> {
    let mut read = QueryRead {
        input: Input::new(reader, capacity.payload.decoded_bytes_per_read),
        length,
        capacity,
        query: RangeQuery {
            segment_end: query.segment_end,
            target: RangeTarget::Graph(query.graph),
            suppression: false,
        },
        scope: None,
    };
    let result = read.summary_graph(query.graph, pruning);
    Ok((read.scope, range_outcome(result)?))
}

struct QueryRead<'a, R> {
    input: Input<R>,
    length: u64,
    capacity: ReadCapacity,
    query: RangeQuery<'a>,
    scope: Option<RangeScope>,
}

struct OpenSegment {
    registry: NonZeroU64,
    index: IndexArea,
    opener: [u8; DIGEST_LENGTH],
}

#[derive(Clone, Copy)]
struct Covered {
    item: usize,
    kind: FrameType,
}

struct PlacedIndex {
    registry: NonZeroU64,
    layout: Layout,
    claims: Claims,
    covered: Vec<Covered>,
    items: FastMap<usize, ItemInput>,
    opener: [u8; DIGEST_LENGTH],
    /// Locally verified frames a reference can resolve against, by item,
    /// with whether each is itself a reference; kept so that no payload is
    /// decoded or charged twice.
    verified: FastMap<usize, (LocalFrame, bool)>,
}

/// A verified covered frame: owned by the caller, or held for later
/// references under its item.
enum Fetched {
    Owned(LocalFrame),
    Kept(usize),
}

impl Fetched {
    fn frame<'a>(&'a self, verified: &'a FastMap<usize, (LocalFrame, bool)>) -> &'a LocalFrame {
        match self {
            Self::Owned(frame) => frame,
            // Proof: `fetch_as` returns `Kept` only for an item it found in,
            // or inserted into, this map, and no entry is ever removed.
            Self::Kept(item) => &verified.get(item).expect("a kept frame stays verified").0,
        }
    }
}

impl PlacedIndex {
    fn frame<'a>(&'a self, fetched: &'a Fetched) -> &'a LocalFrame {
        fetched.frame(&self.verified)
    }
}

impl<R> QueryRead<'_, R>
where
    R: FnMut(u64, &mut [u8]) -> io::Result<()>,
{
    fn answer(&mut self) -> Result<RangeContent, Stop> {
        let open = self.open_segment()?;
        let mut placed = self.verify_index(open)?;
        match self.query.target {
            RangeTarget::Graph(target) => {
                let graph = self.graph(&mut placed, target, None)?;
                Ok(RangeContent::Graph(try_boxed(graph)?))
            }
            RangeTarget::Unit(digest) => {
                let digest = digest
                    .try_into()
                    .map_err(|_| Stop::Unknown(RangeReason::Query))?;
                self.units(&mut placed, digest).map(RangeContent::Units)
            }
        }
    }

    fn summary_graph(
        &mut self,
        target: Option<&str>,
        mut pruning: Option<SummaryPruning<'_>>,
    ) -> Result<RangeGraph, Stop> {
        let open = self.open_segment()?;
        let mut placed = self.verify_index(open)?;
        if let Some(candidate) = &mut pruning
            && candidate.plan.exclude
            && !candidate.validates(&placed, self.scope)
        {
            *candidate.plan = SummaryPlan::FULL_SCAN;
        }
        self.graph(&mut placed, target, pruning.as_ref())
    }

    fn open_segment(&mut self) -> Result<OpenSegment, Stop> {
        let (index_offset, locator) = locate(&mut self.input, self.length, self.query.segment_end)?;
        let index = index_area(
            &mut self.input,
            index_offset,
            locator,
            self.capacity.items,
            self.capacity.payload,
        )?;
        let extent = index.layout.items[0].clone();
        let header_offset = extent.start;
        let length = extent.end - extent.start;
        let invalid = RangeReason::Header;
        let bytes =
            ItemInput::new(extent).bytes(&mut self.input, header_offset, length, invalid)?;
        let item = Item::first(&bytes)
            .map_err(|cause| match cause.kind() {
                DecodeErrorKind::TooLong => Stop::Structure(cause),
                _ => Stop::Unknown(invalid),
            })?
            .filter(|item| item.bytes().len() == bytes.len())
            .ok_or(Stop::Unknown(invalid))?;
        let header = match item.classify(NonZeroU64::MIN) {
            Ok(ItemKind::Header) => Header::decode(item),
            Ok(ItemKind::Resync) => Header::decode_resync(item),
            _ => return Err(Stop::Unknown(invalid)),
        }
        .map_err(|_| Stop::Unknown(invalid))?;
        let opener = header
            .identifier()
            .filter(|_| header.registry_version() <= super::snapshot::transport::REGISTRY)
            .ok_or(Stop::Unknown(invalid))?;
        // The registry that holds a structural index is judged here, after the
        // frame head named its type.
        if index.head.kind == Some(FrameType::StructuralIndex)
            && header.registry_version() < super::snapshot::transport::REGISTRY
        {
            return Err(Stop::Unknown(RangeReason::IndexItem));
        }
        self.scope = Some(RangeScope {
            header_offset,
            index_offset,
            frame_count: None,
        });
        if let RangeTarget::Unit(digest) = self.query.target
            && digest.len() != DIGEST_LENGTH
        {
            return Err(Stop::Unknown(RangeReason::Query));
        }
        Ok(OpenSegment {
            registry: header.registry_version(),
            index,
            opener,
        })
    }

    fn verify_index(&mut self, open: OpenSegment) -> Result<PlacedIndex, Stop> {
        let OpenSegment {
            registry,
            index,
            opener,
        } = open;
        let IndexArea {
            layout,
            mut index,
            head,
        } = index;
        let mut items = FastMap::default();
        let previous = self.local_predecessor(&layout, &mut items, layout.index, &opener)?;
        head.check_full(&mut self.input, &mut index, registry)?;
        let assembled = Assembled::read(&mut self.input, &mut index)?;
        assembled.admit(&mut self.input, &previous, registry)?;
        let frame = verify(assembled, &head, self.capacity.payload, registry, None)?;
        let (count, _) = frame.content().count_and_digest()?;
        let claims = Claims::read(
            frame.payload(),
            registry,
            head.kind == Some(FrameType::StructuralIndex),
        )?;
        self.scope
            .as_mut()
            .expect("a verified index follows an admitted segment opener")
            .frame_count = Some(count);
        claims.verify(count)?;
        let slots = layout.covered(count)?;
        let kinds = claims.runs.iter().flat_map(|run| {
            // Each positive run fits the checked covered frame count.
            std::iter::repeat_n(run.kind, run.count as usize)
        });
        let mut covered = Vec::new();
        covered.try_reserve_exact(slots.len())?;
        covered.extend(
            slots
                .into_iter()
                .zip(kinds)
                .map(|(item, kind)| Covered { item, kind }),
        );
        Ok(PlacedIndex {
            registry,
            layout,
            claims,
            covered,
            items,
            opener,
            verified: FastMap::default(),
        })
    }

    fn local_predecessor(
        &mut self,
        layout: &Layout,
        items: &mut FastMap<usize, ItemInput>,
        item: usize,
        opener: &[u8; DIGEST_LENGTH],
    ) -> Result<[u8; DIGEST_LENGTH], Stop> {
        if item == 1 {
            return Ok(*opener);
        }
        let previous = item - 1;
        predecessor(&mut self.input, Self::item(layout, items, previous)?)
    }

    fn item<'a>(
        layout: &Layout,
        items: &'a mut FastMap<usize, ItemInput>,
        item: usize,
    ) -> Result<&'a mut ItemInput, Stop> {
        if !items.contains_key(&item) {
            items.try_reserve(1)?;
        }
        Ok(items
            .entry(item)
            .or_insert_with(|| ItemInput::new(layout.items[item].clone())))
    }

    fn fetch(&mut self, placed: &mut PlacedIndex, covered: Covered) -> Result<Fetched, Stop> {
        self.fetch_as(placed, covered, false)
    }

    /// Read and verify one covered frame (P7 §3.9 READING A FRAME). A
    /// `dependency` is the target of a reference and must be stored
    /// directly; a referring frame first reads its target once.
    fn fetch_as(
        &mut self,
        placed: &mut PlacedIndex,
        covered: Covered,
        dependency: bool,
    ) -> Result<Fetched, Stop> {
        if let Some((_, reference)) = placed.verified.get(&covered.item) {
            if dependency && *reference {
                return Err(Stop::Unknown(RangeReason::Payload));
            }
            return Ok(Fetched::Kept(covered.item));
        }
        let registry = placed.registry;
        let capacity = self.capacity.payload;
        let previous = {
            let PlacedIndex {
                layout,
                items,
                opener,
                ..
            } = &mut *placed;
            let previous = self.local_predecessor(layout, items, covered.item, opener)?;
            let item = Self::item(layout, items, covered.item)?;
            let head = FrameHead::read(
                &mut self.input,
                item,
                Some(covered.kind),
                Strings::Full {
                    stored_limit: capacity.stored_bytes_per_frame,
                },
                RangeReason::Placement,
            )?;
            head.check_full(&mut self.input, item, registry)?;
            head.admit_payload(&mut self.input, item, capacity, RangeReason::Payload)?;
            head.acquire(&mut self.input, item, capacity)?;
            (head, previous, Assembled::read(&mut self.input, item)?)
        };
        let (head, previous, assembled) = previous;
        assembled.admit(&mut self.input, &previous, registry)?;
        let referenced = if stored_reference::registry_allows(registry) {
            assembled.reference_position(registry)?
        } else {
            None
        };
        let target = match referenced {
            Some(_) if dependency => return Err(Stop::Unknown(RangeReason::Payload)),
            Some(position) => Some((position, self.reference_target(placed, covered, position)?)),
            None => None,
        };
        let one = target.as_ref().map(|(position, fetched)| OneTarget {
            position: *position,
            frame_type: covered.kind as u64,
            bytes: fetched.frame(&placed.verified).payload(),
        });
        let frame = verify(assembled, &head, capacity, registry, one.as_ref())?;
        if stored_reference::registry_allows(registry)
            && stored_reference::eligible_type(covered.kind as u64)
        {
            placed.verified.try_reserve(1)?;
            placed
                .verified
                .insert(covered.item, (frame, referenced.is_some()));
            return Ok(Fetched::Kept(covered.item));
        }
        Ok(Fetched::Owned(frame))
    }

    /// P7 §3.9 REFERENCE LOOKUP: the target must be an earlier covered
    /// ordinary position of the same type, read once and verified as a
    /// direct frame.
    fn reference_target(
        &mut self,
        placed: &mut PlacedIndex,
        covered: Covered,
        position: u64,
    ) -> Result<Fetched, Stop> {
        let ordinal = placed
            .covered
            .binary_search_by_key(&covered.item, |entry| entry.item)
            .map_err(|_| Stop::Unknown(RangeReason::Payload))?;
        let target = usize::try_from(position)
            .ok()
            .filter(|&target| target < ordinal)
            .and_then(|target| placed.covered.get(target).copied())
            .filter(|target| target.kind == covered.kind)
            .ok_or(Stop::Unknown(RangeReason::Payload))?;
        let fetched = self.fetch_as(placed, target, true)?;
        // The target is read as a direct frame: the whole reader's content
        // judgement of its kind applies before its bytes are used.
        let frame = fetched.frame(&placed.verified);
        judge_target_content(target.kind, frame, placed.registry)?;
        Ok(fetched)
    }

    fn units(
        &mut self,
        placed: &mut PlacedIndex,
        digest: &[u8; DIGEST_LENGTH],
    ) -> Result<Vec<RangeUnit>, Stop> {
        let members = &placed.claims.members;
        let start = members.partition_point(|member| member.digest < *digest);
        let end = members.partition_point(|member| member.digest <= *digest);
        for member in &members[start..end] {
            let kind = usize::try_from(member.position)
                .ok()
                .and_then(|index| placed.covered.get(index))
                .map(|entry| entry.kind);
            if kind != Some(FrameType::Pack) {
                return Err(Stop::Unknown(RangeReason::IndexClaims));
            }
        }
        let mut chosen = Vec::new();
        let mut next_member = start;
        for (ordinal, &covered) in placed.covered.iter().enumerate() {
            let first_member = next_member;
            while next_member < end && members[next_member].position == ordinal as u64 {
                next_member += 1;
            }
            let matching = match covered.kind {
                FrameType::Chunk | FrameType::Blob => {
                    self.unit_head_digest(
                        (&placed.layout, &mut placed.items),
                        placed.registry,
                        covered,
                    )? == *digest
                }
                FrameType::Pack => first_member != next_member,
                _ => false,
            };
            if matching {
                push(&mut chosen, (covered, first_member..next_member))?;
            }
        }
        let mut units = Vec::new();
        for (covered, members) in chosen {
            let fetched = self.fetch(placed, covered)?;
            let frame = placed.frame(&fetched);
            match covered.kind {
                FrameType::Chunk | FrameType::Blob => {
                    push(
                        &mut units,
                        loose_unit(frame, covered.kind, digest, covered.item, placed.registry)?,
                    )?;
                }
                FrameType::Pack => {
                    let claimed = placed.claims.members[members]
                        .iter()
                        .map(|member| member.member);
                    pack_units(
                        frame,
                        placed.registry,
                        digest,
                        covered.item,
                        claimed,
                        &mut units,
                    )?;
                }
                _ => unreachable!("the unit target plan only admits chunks, blobs, and packs"),
            }
        }
        Ok(units)
    }

    fn unit_head_digest(
        &mut self,
        (layout, items): (&Layout, &mut FastMap<usize, ItemInput>),
        registry: NonZeroU64,
        covered: Covered,
    ) -> Result<[u8; DIGEST_LENGTH], Stop> {
        let item = Self::item(layout, items, covered.item)?;
        let head = FrameHead::read(
            &mut self.input,
            item,
            Some(covered.kind),
            Strings::Content,
            RangeReason::Placement,
        )?;
        head.check_unit_head(&mut self.input, item, covered.kind, registry)?;
        let content = head
            .field(FrameField::Content)
            .expect("a frame head locates its content field");
        let bytes = item.bytes(
            &mut self.input,
            content.start,
            content.end - content.start,
            RangeReason::Payload,
        )?;
        check_content_shape(covered.kind as u64, Fields::new(&bytes))?;
        let mut fields = Fields::new(&bytes);
        fields.array()?;
        Ok(*fields.fixed_bytes()?)
    }
}
