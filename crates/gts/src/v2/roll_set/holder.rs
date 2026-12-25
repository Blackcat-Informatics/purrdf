// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::cmp::Ordering;
use std::collections::TryReserveError;
use std::io;

use purrdf_iri::vocab::rdf;
use purrdf_xsd::XsdDatatype;
use purrdf_xsd::datatype::XSD_NON_NEGATIVE_INTEGER;
use purrdf_xsd::numeric::read_integer_typed;
use purrdf_xsd::{ops::value_cmp, value::parse_by_iri};

use crate::FastMap;
use crate::v2::fields::push;
use crate::v2::payload::PayloadRefusal;
use crate::v2::sealing::{SealError, SealingInputs};
use crate::v2::{
    ContentError, FoldError, Line, LiteralValue, NESTING_LIMIT, ParitySolveError, PayloadOutcome,
    PayloadUnchecked, RdfFold, RdfGraph, ReadFailure, ReadGraph, ReadLimits, RebuildState,
    SegmentCheckError, SignatureInputs, Term, TermId, read_with_inputs,
};
use crate::wire::blake3_256;

use super::Bounds;
use super::catalogue::{
    Catalogue, CatalogueBinding, CatalogueError, CatalogueMember, content_digest, uses_hash,
};

/// The holder's agreement with one catalogue entry.
#[derive(Debug)]
#[non_exhaustive]
pub enum MemberAgreement {
    /// The supplied file matches the selected identity.
    Complete,
    /// The holder has no file for this member.
    Missing,
    /// The supplied file has a different bound identity or cannot supply one.
    Replaced,
    /// The content identity matches and the file bytes have changed.
    Rewritten,
    /// The holder's read could not support an identity judgment.
    Inconclusive(HolderRefusal),
}

/// Why the holder needs another observation of a file.
#[derive(Debug)]
#[non_exhaustive]
pub enum HolderRefusal {
    /// The holder could not establish whether a member file is available.
    Source(io::Error),
    /// A resource stopped the native read. The original failure is retained.
    Read(CatalogueError),
    /// Capacity refused a payload, recovery or rebuild.
    Capacity,
    /// The whole fold did not yield a usable content digest.
    ContentDigest,
}

/// The holder's source observation for a catalogue entry.
#[derive(Debug)]
#[non_exhaustive]
pub enum MemberInput<'a> {
    /// The holder has the complete bytes of one candidate.
    Bytes(&'a [u8]),
    /// The holder established that no file stands for the entry.
    Missing,
    /// The holder could not obtain a definitive source observation.
    Unavailable(io::Error),
}

/// The holder's observation for one ordinal.
#[derive(Debug)]
#[non_exhaustive]
pub struct MemberObservation {
    /// One-based catalogue ordinal.
    pub ordinal: u64,
    /// Result for the file supplied for this ordinal.
    pub agreement: MemberAgreement,
}

/// The observation of the order of consecutive catalogue members.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OrderObservation {
    /// The first member ends after the next member starts.
    OutOfOrder,
    /// The declared datatype or its values cannot be compared.
    Incomparable,
}

/// A holder finding on adjacent members, independent of their file agreement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OrderFinding {
    /// The two consecutive ordinals.
    pub ordinals: [u64; 2],
    /// Observed relation of their order values.
    pub observation: OrderObservation,
}

/// The results of one holder's reconciliation of a catalogue.
#[derive(Debug)]
#[non_exhaustive]
pub struct Reconciliation {
    /// A result for every catalogue member, in ordinal order.
    pub members: Vec<MemberObservation>,
    /// Out-of-order or incomparable adjacent bounds, in ordinal order.
    pub order: Vec<OrderFinding>,
}

/// The caller's time projection of one checked catalogue entry.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct CatalogueTimes<'a> {
    /// The original catalogue entry.
    pub member: &'a CatalogueMember,
    /// The bounds of the receipt ordering value.
    pub receipt: Bounds,
    /// The separately declared event bounds, when present.
    pub events: Option<Bounds>,
}

impl Catalogue {
    /// Reconcile supplied files with the chosen bindings and check adjacent
    /// catalogue order. The callback supplies a source observation for each
    /// entry. File lookup and placement belong to the caller.
    ///
    /// # Errors
    /// Returns allocation or unavailable catalogue evidence failures. A
    /// resource-inconclusive member observation permits the other members to
    /// be judged.
    pub fn reconcile<'a>(
        &self,
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        mut locate: impl FnMut(&CatalogueMember) -> MemberInput<'a>,
    ) -> Result<Reconciliation, CatalogueError> {
        let mut values = FastMap::default();
        values
            .try_reserve(self.fold().values().len())
            .map_err(CatalogueError::Resource)?;
        values.extend(self.fold().values().iter().map(|(id, value)| (*id, value)));
        let mut members = Vec::new();
        members
            .try_reserve_exact(self.members().len())
            .map_err(CatalogueError::Resource)?;
        for member in self.members() {
            let expected = ExpectedIdentity::read(&values, member)?;
            let agreement = match locate(member) {
                MemberInput::Bytes(bytes) => expected.compare(
                    bytes,
                    self.hash_algorithm().get(),
                    limits,
                    signatures,
                    sealing,
                ),
                MemberInput::Missing => MemberAgreement::Missing,
                MemberInput::Unavailable(error) => {
                    MemberAgreement::Inconclusive(HolderRefusal::Source(error))
                }
            };
            members.push(MemberObservation {
                ordinal: member.ordinal,
                agreement,
            });
        }
        Ok(Reconciliation {
            members,
            order: self.check_order()?,
        })
    }

    /// Project a receipt-ordered catalogue's unsigned tick bounds and its
    /// optional caller-defined event predicates.
    ///
    /// # Errors
    /// Returns an allocation failure, a mismatched ordering declaration, or
    /// malformed, repeated or incomplete application time fields.
    pub fn member_times(
        &self,
        receipt: &str,
        events: Option<[&str; 2]>,
    ) -> Result<Vec<CatalogueTimes<'_>>, CatalogueError> {
        let fold = self.fold();
        let [predicate, datatype] = self.order_definition();
        if iri(fold, predicate) != Some(receipt)
            || iri(fold, datatype) != Some(XSD_NON_NEGATIVE_INTEGER)
            || events.is_some_and(|[from, to]| {
                from == to
                    || from == receipt
                    || to == receipt
                    || from == rdf::TYPE
                    || to == rdf::TYPE
            })
        {
            return Err(CatalogueError::Settings);
        }
        let event_terms = events.map(|pair| {
            pair.map(|name| fold.find_term(&Term::Iri(std::borrow::Cow::Borrowed(name))))
        });
        let fields = event_fields(fold, self.members(), event_terms)?;
        let mut times = Vec::new();
        times
            .try_reserve_exact(self.members().len())
            .map_err(CatalogueError::Resource)?;
        for (index, member) in self.members().iter().enumerate() {
            let receipt = time_bounds(fold, member.order)
                .ok_or(CatalogueError::MemberTimes(member.ordinal))?;
            let events = match fields.as_ref().map_or([None; 2], |fields| fields[index]) {
                [None, None] => None,
                [Some(from), Some(to)] => Some(
                    time_bounds(fold, [from, to])
                        .ok_or(CatalogueError::MemberTimes(member.ordinal))?,
                ),
                _ => return Err(CatalogueError::MemberTimes(member.ordinal)),
            };
            times.push(CatalogueTimes {
                member,
                receipt,
                events,
            });
        }
        Ok(times)
    }

    fn check_order(&self) -> Result<Vec<OrderFinding>, CatalogueError> {
        let fold = self.fold();
        let [_, datatype] = self.order_definition();
        let mut findings = Vec::new();
        for pair in self.members().windows(2) {
            let [left, right] = [&pair[0], &pair[1]];
            let [_, maximum] = left.order;
            let [minimum, _] = right.order;
            let relation = compare_order(fold, datatype, maximum, minimum);
            let observation = match relation {
                Some(Ordering::Greater) => OrderObservation::OutOfOrder,
                Some(_) => continue,
                None => OrderObservation::Incomparable,
            };
            push(
                &mut findings,
                OrderFinding {
                    ordinals: [left.ordinal, right.ordinal],
                    observation,
                },
            )
            .map_err(CatalogueError::Resource)?;
        }
        Ok(findings)
    }
}

impl CatalogueTimes<'_> {
    /// Whether the receipt bounds intersect the closed query interval.
    #[must_use]
    pub const fn received_during(self, query: Bounds) -> bool {
        self.receipt.overlaps(query)
    }

    /// Whether the event bounds intersect the closed query interval.
    #[must_use]
    pub fn events_during(self, query: Bounds) -> bool {
        self.events.is_some_and(|events| events.overlaps(query))
    }
}

/// Select every projected catalogue member whose receipt bounds overlap
/// `query`, preserving the supplied order and including equal endpoints.
pub fn select_by_receipt<'a, 'catalogue>(
    members: &'a [CatalogueTimes<'catalogue>],
    query: Bounds,
) -> impl Iterator<Item = &'a CatalogueTimes<'catalogue>> {
    members
        .iter()
        .filter(move |member| member.received_during(query))
}

/// Select every projected catalogue member with event bounds that overlap
/// `query`, preserving the supplied order and including equal endpoints.
pub fn select_by_events<'a, 'catalogue>(
    members: &'a [CatalogueTimes<'catalogue>],
    query: Bounds,
) -> impl Iterator<Item = &'a CatalogueTimes<'catalogue>> {
    members
        .iter()
        .filter(move |member| member.events_during(query))
}

fn event_fields(
    fold: &RdfFold,
    members: &[CatalogueMember],
    predicates: Option<[Option<TermId>; 2]>,
) -> Result<Option<Vec<[Option<TermId>; 2]>>, CatalogueError> {
    let Some(predicates) = predicates else {
        return Ok(None);
    };
    let mut fields = Vec::new();
    fields
        .try_reserve_exact(members.len())
        .map_err(CatalogueError::Resource)?;
    fields.resize(members.len(), [None; 2]);
    let mut positions = FastMap::default();
    positions
        .try_reserve(members.len())
        .map_err(CatalogueError::Resource)?;
    positions.extend(
        members
            .iter()
            .enumerate()
            .map(|(at, member)| (member.node, at)),
    );
    for line in fold.lines() {
        let Line::Quad([node, predicate, object], None) = line else {
            continue;
        };
        if let Some(field) = predicates
            .iter()
            .position(|value| *value == Some(predicate))
            && let Some(&at) = positions.get(&node)
            && fields[at][field].replace(object).is_some()
        {
            return Err(CatalogueError::MemberTimes(members[at].ordinal));
        }
    }
    Ok(Some(fields))
}

fn iri(fold: &RdfFold, id: TermId) -> Option<&str> {
    let Term::Iri(text) = fold.term(id)? else {
        return None;
    };
    Some(text.as_ref())
}

fn lexical<'a>(fold: &'a RdfFold, id: TermId, datatype_iri: &str) -> Option<&'a str> {
    let Term::Typed { lexical, datatype } = fold.term(id)? else {
        return None;
    };
    (iri(fold, *datatype)? == datatype_iri).then_some(lexical.as_ref())
}

fn time_bounds(fold: &RdfFold, [from, to]: [TermId; 2]) -> Option<Bounds> {
    let read = |id| {
        let text = lexical(fold, id, XSD_NON_NEGATIVE_INTEGER)?;
        u64::try_from(read_integer_typed(text, XsdDatatype::NonNegativeInteger).ok()?).ok()
    };
    Bounds::new(read(from)?, read(to)?).ok()
}

fn compare_order(
    fold: &RdfFold,
    datatype: TermId,
    left: TermId,
    right: TermId,
) -> Option<Ordering> {
    let datatype = iri(fold, datatype)?;
    let read = |id| parse_by_iri(lexical(fold, id, datatype)?, datatype).ok()?;
    value_cmp(&read(left)?, &read(right)?)
}

struct ExpectedIdentity<'a> {
    selected: &'a [u8],
    file: &'a [u8],
    binding: CatalogueBinding,
}

impl<'a> ExpectedIdentity<'a> {
    fn read(
        values: &FastMap<TermId, &'a LiteralValue>,
        member: &CatalogueMember,
    ) -> Result<Self, CatalogueError> {
        let octets = |term| match values.get(&term) {
            Some(LiteralValue::Octets(bytes)) => Ok(bytes.as_slice()),
            _ => Err(CatalogueError::MissingEvidence),
        };
        let file = octets(member.file_digest)?;
        let selected = match member.binding {
            CatalogueBinding::Bytes => file,
            CatalogueBinding::Head => octets(member.head)?,
            CatalogueBinding::Content => octets(
                member
                    .content_digest
                    .ok_or(CatalogueError::MissingEvidence)?,
            )?,
        };
        Ok(Self {
            selected,
            file,
            binding: member.binding,
        })
    }

    fn compare(
        &self,
        bytes: &[u8],
        algorithm: u64,
        mut limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
    ) -> MemberAgreement {
        if self.binding == CatalogueBinding::Content {
            limits.labelling.get_or_insert_default();
        }
        let mut graph = match read_with_inputs(bytes, limits, signatures, sealing) {
            Ok(ReadGraph::Second(graph)) => graph,
            Err(error) if resource_failure(&error.failure) => {
                return MemberAgreement::Inconclusive(HolderRefusal::Read(CatalogueError::read(
                    error,
                )));
            }
            _ => return MemberAgreement::Replaced,
        };
        if hard_depth(&graph) {
            return MemberAgreement::Replaced;
        }
        for failures in [&mut graph.frame_failures, &mut graph.opaque_items] {
            if let Some(at) = failures
                .iter()
                .position(|error| resource_failure(&error.failure))
            {
                let error = failures.swap_remove(at);
                return MemberAgreement::Inconclusive(HolderRefusal::Read(CatalogueError::read(
                    error,
                )));
            }
        }
        if graph.item_refusal.is_some()
            || graph.recovery_refusal.is_some()
            || graph.frame_wire.iter().any(|frame| {
                frame.payload == PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            })
            || graph
                .rebuilds
                .iter()
                .any(|result| matches!(result.state, RebuildState::Refused { .. }))
        {
            return MemberAgreement::Inconclusive(HolderRefusal::Capacity);
        }
        if algorithm != crate::v2::BLAKE3_256 || !uses_hash(&graph, algorithm) {
            return MemberAgreement::Replaced;
        }
        let actual = match self.binding {
            CatalogueBinding::Bytes => blake3_256(bytes),
            CatalogueBinding::Head => {
                let Some((head, _)) = graph.append_tail.last_segment else {
                    return MemberAgreement::Replaced;
                };
                head
            }
            CatalogueBinding::Content => {
                let Some(digest) = content_digest(&graph) else {
                    return MemberAgreement::Inconclusive(HolderRefusal::ContentDigest);
                };
                digest
            }
        };
        if actual != self.selected {
            return MemberAgreement::Replaced;
        }
        if self.binding == CatalogueBinding::Content && blake3_256(bytes) != self.file {
            MemberAgreement::Rewritten
        } else {
            MemberAgreement::Complete
        }
    }
}

fn hard_depth(graph: &RdfGraph<'_>) -> bool {
    graph
        .item_refusal
        .is_some_and(|refusal| refusal.nesting && refusal.limit >= NESTING_LIMIT as u64)
        || graph
            .frame_failures
            .iter()
            .chain(&graph.opaque_items)
            .any(|error| {
                matches!(
                    error.failure,
                    ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)
                        | ReadFailure::Seal(SealError::Nesting)
                ) || matches!(
                    error.failure,
                    ReadFailure::DetectionDepth { limit, .. } | ReadFailure::ItemDepth { limit, .. }
                        if limit >= NESTING_LIMIT
                )
            })
}

fn resource_failure(failure: &ReadFailure) -> bool {
    match failure {
        ReadFailure::ItemDepth { limit, .. } | ReadFailure::DetectionDepth { limit, .. } => {
            *limit < NESTING_LIMIT
        }
        ReadFailure::NestingBound { limit, .. } => *limit < NESTING_LIMIT as u64,
        ReadFailure::BundleReport(error) => {
            error.kind() == io::ErrorKind::OutOfMemory
                || error
                    .original()
                    .get_ref()
                    .is_some_and(<dyn std::error::Error + Send + Sync>::is::<TryReserveError>)
        }
        ReadFailure::ItemCapacity { .. }
        | ReadFailure::DetectionBytes { .. }
        | ReadFailure::DetectionWork { .. }
        | ReadFailure::Stopped(_)
        | ReadFailure::Labelling(_)
        | ReadFailure::RebuildCapacity(_)
        | ReadFailure::SegmentKeyUnavailable
        | ReadFailure::FailedOpenings
        | ReadFailure::RecoveryRefused(_)
        | ReadFailure::Content(ContentError::FormedCapacity(_) | ContentError::Resource(_))
        | ReadFailure::Fold(FoldError::Resource(_))
        | ReadFailure::ParityRepair(ParitySolveError::Resource(_))
        | ReadFailure::Segment(
            SegmentCheckError::Payload(_)
            | SegmentCheckError::ParityHistory(_)
            | SegmentCheckError::IndexHistory(_),
        )
        | ReadFailure::Seal(SealError::Allocation(_) | SealError::Reservation(_))
        | ReadFailure::PayloadRefusal(
            PayloadRefusal::StoredSize(_)
            | PayloadRefusal::DecodedSize(_)
            | PayloadRefusal::TotalDecoded(_)
            | PayloadRefusal::Inherited {
                unknown_codec: false,
                ..
            },
        ) => true,
        _ => false,
    }
}
